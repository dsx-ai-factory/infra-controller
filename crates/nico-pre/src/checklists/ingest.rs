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

//! `nico-pre-ingest`: ingestion readiness before the first host is approved, and, per scope, the
//! checks made from a vantage point inside a segment NICo manages.
//!
//! A run without a scope runs the checks that need no host: the three whose id area is not a scope.
//! Each scope names a vantage, and its checks are `ingest.<scope>.<name>`: they are made on demand
//! for a host that is stuck during ingestion, from that host or from its DPU, and a run without
//! that scope defers them. The staging host, the control-plane hosts and the probes that send a
//! packet to a gateway are not vantage points; those checks are in `fabric`.

use std::sync::OnceLock;

use crate::check::{Row, Status};
use crate::harness::{self, Check, Ctx};

/// A vantage point: where a check of the scope runs from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Scope {
    /// A managed host in the admin network, the network a host is in until a tenant has it, with
    /// NICo as its tenant: DNS, NTP, the MTU, the PXE fetch and the DHCP relay as that host sees
    /// them. The address to test, given with `--host` (planned), is the host's own, reached over SSH.
    AdminData,
    /// The DPU of such a host: its uplinks, BGP peering, default route and registry TLS. The
    /// address to test, given with `--host` (planned), is the DPU's OOB address.
    AdminDpuData,
    /// The DPU of a managed host over its OOB network: the gateways of the managed-host OOB
    /// segments, the NICo API, the MTU, the DHCP relay and, with DPF, the BFB registry and
    /// the DPU cluster. The address to test, given with `--host` (planned), is the DPU's OOB address.
    MhDpuOob,
    /// The DPU of a managed host in a tenant network: the same basics as `admin-dpu-data`. The
    /// address to test, given with `--host` (planned), is the DPU's OOB address.
    MhDpuData,
    /// A managed host in a tenant network, over its data address: the MTU and the PXE fetch. The
    /// tenant's OS may not allow it, so this scope is not a priority.
    MhData,
}

impl Scope {
    const ALL: [Scope; 5] = [
        Scope::AdminData,
        Scope::AdminDpuData,
        Scope::MhDpuOob,
        Scope::MhDpuData,
        Scope::MhData,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Scope::AdminData => "admin-data",
            Scope::AdminDpuData => "admin-dpu-data",
            Scope::MhDpuOob => "mh-dpu-oob",
            Scope::MhDpuData => "mh-dpu-data",
            Scope::MhData => "mh-data",
        }
    }

    /// Where the scope's checks run from, for the text that defers them.
    fn vantage(self) -> &'static str {
        match self {
            Scope::AdminData => "a managed host in the admin network",
            Scope::AdminDpuData => "the DPU of a managed host in the admin network",
            Scope::MhDpuOob => "the DPU of a managed host, over its OOB network",
            Scope::MhDpuData => "the DPU of a managed host in a tenant network",
            Scope::MhData => "a managed host in a tenant network",
        }
    }

    /// The scope a check belongs to: the area of its id, `ingest.<area>.<name>`, when the area
    /// names a scope. The checks of no scope are the default of a run.
    fn of(id: &str) -> Option<Scope> {
        let area = id.split('.').nth(1)?;
        Scope::ALL.into_iter().find(|s| s.name() == area)
    }
}

static SCOPE: OnceLock<Option<Scope>> = OnceLock::new();

/// Sets the scope of this run, from the command line. Set once, before the checklist runs.
pub(crate) fn configure_scope(scope: Option<Scope>) {
    SCOPE.set(scope).ok();
}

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

/// Whether a run with `scope` leaves the check `id` out: with a scope, a check of another scope or
/// of none; without one, a check of any scope.
fn is_outside(scope: Option<Scope>, id: &str) -> bool {
    match scope {
        Some(scope) => Scope::of(id) != Some(scope),
        None => Scope::of(id).is_some(),
    }
}

/// Why the check `id` is not run.
fn deferral(scope: Option<Scope>, id: &str) -> String {
    match (scope, Scope::of(id)) {
        (Some(scope), _) => format!("outside --scope {}", scope.name()),
        (None, Some(of)) => format!(
            "needs --scope {} (from {}; planned for v2.7)",
            of.name(),
            of.vantage()
        ),
        (None, None) => String::new(),
    }
}

/// Runs the ingest table. Without a scope the checks of no scope run and each scoped check is
/// reported as deferred; with a scope only its checks run and the rest are deferred. A check named
/// in `--only` that the run leaves out is an error that says so.
pub(super) fn run(ctx: &Ctx, only: &[String], skip: &[String]) -> Vec<Row> {
    let scope = scope();
    let outside = |id: &str| is_outside(scope, id);
    let known = |id: &str| CHECKS.iter().any(|c| c.id == id);
    let mut rows: Vec<Row> = only
        .iter()
        .filter(|id| known(id) && outside(id))
        .map(|id| {
            let (expected, fix) = match (scope, Scope::of(id)) {
                (Some(_), of) => (
                    "a check inside the --scope of this run",
                    // The scope the check belongs to, when it has one: a rerun without --scope
                    // would reject it again.
                    of.map_or(
                        "run it without --scope, or name a check of the scope (`nico-pre checks` lists the ids)".to_string(),
                        |s| format!("run it with `--scope {}`", s.name()),
                    ),
                ),
                (None, of) => (
                    "a check of a run without --scope",
                    of.map_or(String::new(), |s| format!("run it with `--scope {}`", s.name())),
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
    // `--only` ids that name a check left out are answered above; what is left selects among the
    // checks inside. Nothing left of a non-empty list selects nothing.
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
        id: "ingest.expected-machines.parse",
        expected: "the expected-machines file parses and matches the fleet",
        detail: "Reads: `collaterals.expectedMachines`, parsed with the type the seed and \
                 `nico-admin-cli` use; `fleet.hosts` (model, gpu, count) and `fleet.dpu`.\n\
                 Pass: the file parses; the entry count equals the sum of `fleet.hosts[].count`; \
                 every entry's model is in `fleet`; serials unique; observed `128 entries, models \
                 match fleet, serials unique`.\n\
                 Warn: fewer entries than the fleet count (partial ingestion planned).\n\
                 Fail: a parse error (line quoted), a serial whose model is not in `fleet`, a \
                 duplicate serial, more entries than the fleet; fix: edit the file or `fleet`.\n\
                 Skip: when `collaterals.expectedMachines` is not named.\n\
                 Test: fixture files; cases: matching passes; a model not in fleet fails naming \
                 the serial; a duplicate serial fails; 100 of 128 warns; malformed YAML fails \
                 with the line.",
        run: None,
    },
    Check {
        id: "ingest.credentials.sources",
        expected: "the BMC root and UEFI credential sources resolve",
        detail: "Reads: `credentials.bmcRoot` and `credentials.uefi` by source (a `file` path, an \
                 `env` name, or a store); whether each resolves to a non-empty value. The value \
                 is never read into the output.\n\
                 Pass: both sources resolve to a non-empty value; observed `bmcRoot: file \
                 present; uefi: env set`.\n\
                 Fail: a file missing or empty, a variable unset or empty, a store refusing; \
                 observed names the source, never the value; fix: set it.\n\
                 Skip: never.\n\
                 Test: a temporary file and an environment variable set in the test; cases: both \
                 present passes; an empty file fails; the variable unset fails naming it; the \
                 observed text never contains the test value (asserted in every case).",
        run: None,
    },
    Check {
        id: "ingest.bmc.reach",
        expected: "a sample of managed host BMCs answers from the host `nico-pre` runs on",
        detail: "Reads: a sample of managed host BMC addresses from \
                 `collaterals.expectedMachines`; a `GET /redfish/v1` from the host `nico-pre` \
                 runs on, through the BMC segments' gateways, with `credentials.bmcRoot`.\n\
                 Pass: every sampled BMC answers; observed `10 of 10 sampled BMCs answer`.\n\
                 Warn: some unanswered, below a threshold (hosts not racked yet); observed names \
                 them.\n\
                 Fail: none answering, or 401 on all (a credential problem); observed names the \
                 addresses tried; fix: the route from this host or the credential.\n\
                 Skip: when no BMC address is known yet.\n\
                 Test: bmc-mock instances with the test host as the sending host; cases: all \
                 answer passes; a few unreachable warns naming them; all 401 fails naming the \
                 credential.",
        run: None,
    },
    Check {
        id: "ingest.admin-data.dns",
        expected: "the API name resolves to the API VIP from a host in the admin network, through the site's resolver",
        detail: "Planned for v2.7; not implemented. Runs from a managed host in the admin \
                 network: the address given with `--host` is the host's address in the admin \
                 network, reached over SSH. Reads: the API name and `network.serviceVips.api`, \
                 `network.nameServer`; with External DNS the `.forge` names. The control-plane \
                 view of the same question is `fabric.dns.resolution`, which a run of `nico-pre \
                 fabric` makes from the site controllers.",
        run: None,
    },
    Check {
        id: "ingest.admin-data.ntp",
        expected: "every NTP server answers from a host in the admin network with a synchronised stratum and an offset under a second",
        detail: "Planned for v2.7; not implemented. Runs from a managed host in the admin \
                 network: the address given with `--host` is the host's address in the admin \
                 network, reached over SSH. Reads: `network.ntpServers`; an SNTP query to each \
                 server. The control-plane view of the same question is `fabric.ntp.sync`, \
                 which a run of `nico-pre fabric` makes from the site controllers.",
        run: None,
    },
    Check {
        id: "ingest.admin-data.mtu",
        expected: "a do-not-fragment packet the size of the admin segment's MTU reaches its gateway from a host in the admin network",
        detail: "Planned for v2.7; not implemented. Runs from a managed host in the admin \
                 network: the address given with `--host` is the host's address in the admin \
                 network, reached over SSH. Reads: the admin segment's gateway and `mtu`, \
                 `network.pathMtu`; `ping -M do` of that size. The control-plane view of the \
                 same question is `fabric.mtu.path`, which a run of `nico-pre fabric` makes \
                 from the site controllers.",
        run: None,
    },
    Check {
        id: "ingest.admin-data.pxe",
        expected: "nico-pxe answers on its VIP and serves the host boot artifact completely to a host in the admin network",
        detail: "Planned for v2.7; not implemented. Runs from a managed host in the admin \
                 network: the address given with `--host` is the host's address in the admin \
                 network, reached over SSH. Reads: `network.serviceVips.pxe`; a `HEAD` and a \
                 full download of the boot artifact, with the bytes received against \
                 `Content-Length`. There is no control-plane view of it: `fabric` has no check \
                 for the same question.",
        run: None,
    },
    Check {
        id: "ingest.admin-data.dhcp-relay",
        expected: "a discover from a host in the admin network reaches the planned DHCP VIP with Option 82 and no other server answers",
        detail: "Planned for v2.7; not implemented. Runs from a managed host in the admin \
                 network: the address given with `--host` is the host's address in the admin \
                 network, reached over SSH. Reads: `network.serviceVips.dhcp`; a DHCPDISCOVER \
                 sent from the host. There is no control-plane view of it: `fabric` has no \
                 check for the same question.",
        run: None,
    },
    Check {
        id: "ingest.admin-dpu-data.ports",
        expected: "both uplinks of a managed DPU are up with LLDP neighbours on the expected ToRs",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host in the \
                 admin network: the address given with `--host` is the DPU's OOB address, \
                 reached over SSH. Reads: the DPU's uplink ports and their LLDP neighbours \
                 (`lldpcli`, `ip link`). The control-plane view of the same question is \
                 `fabric.uplinks.lldp`, which a run of `nico-pre fabric` makes from the site \
                 controllers.",
        run: None,
    },
    Check {
        id: "ingest.admin-dpu-data.bgp",
        expected: "a managed DPU's BGP sessions to the ToRs are established, with EVPN routes received",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host in the \
                 admin network: the address given with `--host` is the DPU's OOB address, \
                 reached over SSH. Reads: FRR `show bgp summary json` in the DPU's HBN \
                 container. The control-plane view of the same question is \
                 `fabric.bgp.sessions` and `fabric.evpn.peering`, which a run of `nico-pre \
                 fabric` makes from the site controllers.",
        run: None,
    },
    Check {
        id: "ingest.admin-dpu-data.default-route",
        expected: "a managed DPU's FRR has a default route learnt the way the plan says",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host in the \
                 admin network: the address given with `--host` is the DPU's OOB address, \
                 reached over SSH. Reads: `network.defaultRoute`; FRR `show ip route 0.0.0.0/0 \
                 json` in the DPU's HBN container. The control-plane view of the same question \
                 is `fabric.default-route`, which a run of `nico-pre fabric` makes from the \
                 site controllers.",
        run: None,
    },
    Check {
        id: "ingest.admin-dpu-data.registry-tls",
        expected: "the registry's TLS handshake succeeds from a managed DPU in the admin network",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host in the \
                 admin network: the address given with `--host` is the DPU's OOB address, \
                 reached over SSH. Reads: `hosts.registryHost`; a `curl` of `/v2/` verifying \
                 against the registry's CA. The control-plane view of the same question is \
                 `fabric.registry.tls`, which a run of `nico-pre fabric` makes from the site \
                 controllers.",
        run: None,
    },
    Check {
        id: "ingest.mh-dpu-oob.gateway",
        expected: "a managed host's DPU reaches the gateway of every managed-host OOB segment over its OOB network",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host, over \
                 its OOB network: the address given with `--host` is the DPU's OOB address, \
                 reached over SSH. Reads: each `network.segments.managedHostBmc` gateway; \
                 `ping` from the DPU's OOB address. The control-plane view of the same question \
                 is `fabric.bmc-segments.gateway`, which a run of `nico-pre fabric` makes from \
                 the site controllers.",
        run: None,
    },
    Check {
        id: "ingest.mh-dpu-oob.api",
        expected: "a managed host's DPU reaches the NICo API from its OOB network, as its dpu-agent does",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host, over its \
                 OOB network: the address given with `--host` is the DPU's OOB address, reached \
                 over SSH. Reads: `network.serviceVips.api` and the external gRPC port of the \
                 `nico-api` Service; a TCP connection and a TLS handshake from the DPU's OOB \
                 address. The dpu-agent on the DPU calls the NICo API for discovery and \
                 everything after it. DHCP from the segment goes through the segment's relay, not \
                 straight to the DHCP VIP, and is `ingest.mh-dpu-oob.dhcp-relay`'s question. The \
                 staging host's view of the API is `stage.reach.api`.",
        run: None,
    },
    Check {
        id: "ingest.mh-dpu-oob.api-by-name",
        expected: "a managed host's DPU resolves the NICo API name and connects to what it returns, as its dpu-agent does",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host, over its \
                 OOB network: the address given with `--host` is the DPU's OOB address, reached \
                 over SSH. Reads: the name the agent connects to (`carbide-api.forge`, or the \
                 rebranded name of a rebuilt agent), `network.serviceVips.api` and the external \
                 gRPC port of the `nico-api` Service. The name is resolved on the DPU, through \
                 its own resolver, and a TCP connection and a TLS handshake are made to the \
                 address it returns.\n\
                 Fail: the name does not resolve; it resolves to an address other than the API \
                 VIP; the connection or the handshake fails.\n\
                 It is the path the agent takes, name first. `ingest.mh-dpu-oob.api` connects to \
                 the VIP directly and `ingest.mh-dpu-oob.dns` resolves the names without \
                 connecting, so the three tell apart a route that is broken, a name that is \
                 wrong and a name that is right but not reachable.",
        run: None,
    },
    Check {
        id: "ingest.mh-dpu-oob.dns",
        expected: "the names the DPU agent queries resolve from a managed host's DPU over its OOB network",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host, over its \
                 OOB network: the address given with `--host` is the DPU's OOB address, reached \
                 over SSH. Reads: the resolver the DPU uses (the one DHCP hands its OOB network); \
                 the names the agent queries, which depend on the image it was built from \
                 (`carbide-api.forge`, `carbide-pxe.forge`, `carbide-ntp.forge` and `socks.forge` \
                 in a stock agent, the rebranded names in a rebuilt one); each looked up from the \
                 DPU and compared with the planned service VIP.\n\
                 Fail: `carbide-api.forge` (or its rebranded name) does not resolve, or resolves \
                 to another address than the API VIP, since the agent cannot reach the API \
                 without it. `carbide-pxe.forge` does not resolve: an agent built before the fix \
                 of #9248 exits at startup, and DHCP needs the address to boot a host.\n\
                 Warn: `carbide-ntp.forge` does not resolve (the agent tolerates it); a name \
                 resolves to an address that is not the planned VIP.\n\
                 Why a check on the DPU: the DPU resolves through its own OOB resolver, a \
                 different path from the site controller's (`fabric.dns.resolution`) and from a \
                 host's (`ingest.admin-data.dns`).",
        run: None,
    },
    Check {
        id: "ingest.mh-dpu-oob.mtu",
        expected: "a do-not-fragment packet the size of the segment's MTU reaches the gateway of the OOB and BMC segments from a managed host's DPU",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host, over \
                 its OOB network: the address given with `--host` is the DPU's OOB address, \
                 reached over SSH. Reads: each OOB and `managedHostBmc` gateway and `mtu`, \
                 `network.pathMtu`; `ping -M do` of that size. The control-plane view of the \
                 same question is `fabric.mtu.path`, which a run of `nico-pre fabric` makes \
                 from the site controllers.",
        run: None,
    },
    Check {
        id: "ingest.mh-dpu-oob.dhcp-relay",
        expected: "a discover from a managed host's DPU OOB network reaches the planned DHCP VIP with Option 82 and no other server answers",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host, over \
                 its OOB network: the address given with `--host` is the DPU's OOB address, \
                 reached over SSH. Reads: `network.serviceVips.dhcp`; a DHCPDISCOVER sent from \
                 the DPU's OOB address. There is no control-plane view of it: `fabric` has no \
                 check for the same question.",
        run: None,
    },
    Check {
        id: "ingest.mh-dpu-oob.bfb-registry",
        expected: "with DPF installed, a managed host's DPU BMC and the DPU reach the BFB registry over HTTP",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host, over \
                 its OOB network: the address given with `--host` is the DPU's OOB address, \
                 reached over SSH. Reads: the registry address the DPF provisioning controller \
                 builds; an HTTP request from the DPU and from its BMC. The control-plane view \
                 of the same question is `fabric.dpf.bfb-registry`, which a run of `nico-pre \
                 fabric` makes from the site controllers.",
        run: None,
    },
    Check {
        id: "ingest.mh-dpu-oob.dpu-cluster",
        expected: "with DPF installed, a managed host's DPU reaches the endpoint it joins the DPU cluster at",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host, over \
                 its OOB network: the address given with `--host` is the DPU's OOB address, \
                 reached over SSH. Reads: the DPU cluster's endpoint (the `DPUCluster` VIP and \
                 the NodePort of its `kube-apiserver` Service); a TCP connection from the DPU. \
                 The control-plane view of the same question is `fabric.dpf.cluster-vip`, which \
                 a run of `nico-pre fabric` makes from the site controllers.",
        run: None,
    },
    Check {
        id: "ingest.mh-dpu-data.ports",
        expected: "both uplinks of a managed DPU in a tenant network are up with LLDP neighbours on the expected ToRs",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host in a \
                 tenant network: the address given with `--host` is the DPU's OOB address, \
                 reached over SSH. Reads: the DPU's uplink ports and their LLDP neighbours \
                 (`lldpcli`, `ip link`). The control-plane view of the same question is \
                 `fabric.uplinks.lldp`, which a run of `nico-pre fabric` makes from the site \
                 controllers.",
        run: None,
    },
    Check {
        id: "ingest.mh-dpu-data.bgp",
        expected: "a managed DPU's BGP sessions to the ToRs in a tenant network are established, with EVPN routes received",
        detail: "Planned for v2.7; not implemented. Runs from the DPU of a managed host in a \
                 tenant network: the address given with `--host` is the DPU's OOB address, \
                 reached over SSH. Reads: FRR `show bgp summary json` in the DPU's HBN \
                 container. The control-plane view of the same question is \
                 `fabric.bgp.sessions` and `fabric.evpn.peering`, which a run of `nico-pre \
                 fabric` makes from the site controllers.",
        run: None,
    },
    Check {
        id: "ingest.mh-data.mtu",
        expected: "a do-not-fragment packet the size of the segment's MTU reaches its gateway from a managed host in a tenant network",
        detail: "Planned for v2.7; not implemented. Runs from a managed host in a tenant \
                 network: the address given with `--host` is the host's data address, reached \
                 over SSH. Reads: the host's segment gateway and `mtu`, `network.pathMtu`; \
                 `ping -M do` of that size. The control-plane view of the same question is \
                 `fabric.mtu.path`, which a run of `nico-pre fabric` makes from the site \
                 controllers.",
        run: None,
    },
    Check {
        id: "ingest.mh-data.pxe",
        expected: "nico-pxe answers on its VIP and serves the host boot artifact completely to a managed host in a tenant network",
        detail: "Planned for v2.7; not implemented. Runs from a managed host in a tenant \
                 network: the address given with `--host` is the host's data address, reached \
                 over SSH. Reads: `network.serviceVips.pxe`; a `HEAD` and a full download of \
                 the boot artifact. There is no control-plane view of it: `fabric` has no check \
                 for the same question.",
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

    const DEFAULT: [&str; 3] = [
        "ingest.expected-machines.parse",
        "ingest.credentials.sources",
        "ingest.bmc.reach",
    ];

    /// The area of every id is a check of no scope or the name of a scope, and each scope has
    /// checks: `--scope X` selects exactly the ids `ingest.X.*`.
    #[test]
    fn a_scope_is_the_area_of_its_ids() {
        let default_areas = ["expected-machines", "credentials", "bmc"];
        for c in CHECKS {
            let parts: Vec<&str> = c.id.split('.').collect();
            assert_eq!(parts.len(), 3, "{}", c.id);
            assert_eq!(parts[0], "ingest", "{}", c.id);
            let scoped = Scope::of(c.id);
            assert_eq!(
                scoped.is_some(),
                !default_areas.contains(&parts[1]),
                "{}",
                c.id
            );
            if let Some(s) = scoped {
                assert_eq!(s.name(), parts[1], "{}", c.id);
            }
        }
        for s in Scope::ALL {
            assert!(
                CHECKS.iter().any(|c| Scope::of(c.id) == Some(s)),
                "{} has no check",
                s.name()
            );
        }
        let defaults: Vec<&str> = CHECKS
            .iter()
            .filter(|c| Scope::of(c.id).is_none())
            .map(|c| c.id)
            .collect();
        assert_eq!(defaults, DEFAULT);
    }

    /// Without a scope the three checks of no scope run, as before, and every scoped check is one
    /// deferred result naming its scope and where it runs from.
    #[test]
    fn a_run_without_a_scope_runs_the_default_checks_and_defers_the_rest() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let rows = with_test_scope(None, || run(ctx, &[], &[]));
            assert_eq!(ids(&rows)[..3], DEFAULT);
            for r in &rows[..3] {
                assert_eq!(
                    (r.status, r.observed.as_str()),
                    (Status::Warn, "not implemented yet")
                );
            }
            let scoped = &rows[3..];
            assert_eq!(scoped.len(), CHECKS.len() - 3);
            for r in scoped {
                assert_eq!(r.status, Status::Skip, "{}", r.id);
                let of = Scope::of(&r.id).unwrap();
                assert_eq!(
                    r.observed,
                    format!(
                        "deferred: needs --scope {} (from {}; planned for v2.7)",
                        of.name(),
                        of.vantage()
                    ),
                    "{}",
                    r.id
                );
            }
        });
    }

    /// With a scope only its checks run (here not written yet, so each says so) and every other
    /// check is deferred, naming the scope.
    #[test]
    fn a_scope_runs_its_own_checks_only() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            for scope in Scope::ALL {
                let rows = with_test_scope(Some(scope), || run(ctx, &[], &[]));
                assert_eq!(rows.len(), CHECKS.len(), "{}", scope.name());
                for r in &rows {
                    if Scope::of(&r.id) == Some(scope) {
                        assert_eq!(r.status, Status::Warn, "{}", r.id);
                        assert_eq!(r.observed, "not implemented yet", "{}", r.id);
                    } else {
                        assert_eq!(r.status, Status::Skip, "{}", r.id);
                        assert_eq!(
                            r.observed,
                            format!("deferred: outside --scope {}", scope.name()),
                            "{}",
                            r.id
                        );
                    }
                }
            }
        });
    }

    /// `--only` naming a check the run leaves out is an error that says what to run instead; one
    /// the run includes selects it alone; `--skip` removes a check from the run and its deferral.
    #[test]
    fn only_and_skip_follow_the_scope() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let scoped = vec!["ingest.admin-data.dns".to_string()];
            let rows = with_test_scope(None, || run(ctx, &scoped, &[]));
            assert_eq!(ids(&rows), ["ingest.admin-data.dns"]);
            assert_eq!(rows[0].status, Status::Error);
            assert!(
                rows[0].observed.starts_with("needs --scope admin-data"),
                "{rows:?}"
            );
            assert!(
                rows[0]
                    .fix
                    .as_deref()
                    .is_some_and(|f| f.contains("--scope admin-data")),
                "{rows:?}"
            );

            let rows = with_test_scope(Some(Scope::MhData), || run(ctx, &scoped, &[]));
            assert_eq!(rows[0].status, Status::Error);
            assert_eq!(rows[0].observed, "outside --scope mh-data");

            let default = vec!["ingest.bmc.reach".to_string()];
            let rows = with_test_scope(Some(Scope::MhData), || run(ctx, &default, &[]));
            assert_eq!(rows[0].status, Status::Error);
            let rows = with_test_scope(None, || run(ctx, &default, &[]));
            assert_eq!(ids(&rows), ["ingest.bmc.reach"]);
            assert_eq!(rows[0].status, Status::Warn);

            let inside = vec!["ingest.mh-data.pxe".to_string()];
            let rows = with_test_scope(Some(Scope::MhData), || run(ctx, &inside, &[]));
            assert_eq!(ids(&rows), ["ingest.mh-data.pxe"]);
            assert_eq!(rows[0].status, Status::Warn);

            let skip = vec![
                "ingest.admin-data.dns".to_string(),
                "ingest.bmc.reach".to_string(),
            ];
            let rows = with_test_scope(None, || run(ctx, &[], &skip));
            assert_eq!(rows.len(), CHECKS.len() - 2);
            assert!(!ids(&rows).contains(&"ingest.admin-data.dns"));
        });
    }
}
