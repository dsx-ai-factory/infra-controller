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

//! `nico-pre-stage`: the staging host can run setup.sh and reach every site controller and BMC.
//!
//! The checks here run from the host `nico-pre` runs on, usually the staging host. Those that
//! need a later stage of the bring-up are in a scope: a run without it defers them.

mod api;
mod dhcp_relay_path;
mod mh_oob_gateways;

use std::sync::OnceLock;

use crate::check::{Row, Status};
use crate::harness::{self, Check, Ctx};

/// The OOB gateway check: reachable before Core, and part of the post-Core run as well.
const MH_OOB_GATEWAYS: &str = "stage.reach.mh-oob-gateways";

/// Which checks can run at a stage of the bring-up, as `--scope` selects them. The others are
/// reported as deferred, naming the scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Scope {
    /// What needs Core deployed (`setup.sh` phase 6): the NICo API answers on its VIP, and a DHCP
    /// request sent to the gateway of a managed-host segment is forwarded to the NICo DHCP server.
    /// Before Core nothing holds the VIP and there is no DHCP server to answer; a run without
    /// this scope defers the checks. The OOB gateway check needs no Core and runs without a scope
    /// too, and a run of this scope includes it, so the post-Core run covers all three.
    CoreInstalled,
    /// Every check of the table, the staged ones included, whatever the stage of the bring-up.
    All,
}

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Scope::CoreInstalled => "core-installed",
            Scope::All => "all",
        }
    }

    /// Where in the bring-up the checks of a staged scope become possible, for the text that
    /// defers them.
    fn stage(self) -> &'static str {
        match self {
            Scope::CoreInstalled => "after setup.sh phase 6, with Core deployed",
            Scope::All => "",
        }
    }

    /// The checks of the scope. `All` names none here: it takes every check, see [`Scope::includes`].
    fn checks(self) -> &'static [&'static str] {
        match self {
            Scope::CoreInstalled => &["stage.dhcp.relay-path", "stage.reach.api"],
            Scope::All => &[],
        }
    }

    /// Whether a run with this scope runs the check `id`. The OOB gateway check is admitted here
    /// and not listed in [`Scope::checks`]: it needs no Core, so a run without a scope must not
    /// defer it, which listing it as a check of the staged scope would do.
    fn includes(self, id: &str) -> bool {
        self == Scope::All
            || (self == Scope::CoreInstalled && id == MH_OOB_GATEWAYS)
            || self.checks().contains(&id)
    }

    /// The staged scope that holds the check `id`, if any.
    fn staged_for(id: &str) -> Option<Scope> {
        [Scope::CoreInstalled]
            .into_iter()
            .find(|s| s.checks().contains(&id))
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

/// Whether a run with `scope` leaves the check `id` out: with a scope, a check it does not
/// include; without one, a check of a staged scope.
fn is_outside(scope: Option<Scope>, id: &str) -> bool {
    match scope {
        Some(scope) => !scope.includes(id),
        None => Scope::staged_for(id).is_some(),
    }
}

/// Why the check `id` is not run.
fn deferral(scope: Option<Scope>, id: &str) -> String {
    match (scope, Scope::staged_for(id)) {
        (Some(scope), _) => format!("outside --scope {}", scope.name()),
        (None, Some(staged)) => format!("needs --scope {} ({})", staged.name(), staged.stage()),
        (None, None) => String::new(),
    }
}

/// Runs the stage table. Without a scope the checks of no scope run and each staged check is
/// reported as deferred; with a scope only its checks run and the rest are deferred; `all` runs
/// the table. A check named in `--only` that the run leaves out is an error that says so.
pub(super) fn run(ctx: &Ctx, only: &[String], skip: &[String]) -> Vec<Row> {
    let scope = scope();
    let outside = |id: &str| is_outside(scope, id);
    let known = |id: &str| CHECKS.iter().any(|c| c.id == id);
    let mut rows: Vec<Row> = only
        .iter()
        .filter(|id| known(id) && outside(id))
        .map(|id| {
            let (expected, fix) = match (scope, Scope::staged_for(id)) {
                (Some(_), _) => (
                    "a check inside the --scope of this run",
                    "run it without --scope, or name a check of the scope (`nico-pre checks` lists the ids)".to_string(),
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
        id: "stage.tools.versions",
        expected: "kubectl, helm and the other setup.sh tools at the tested versions",
        detail: "Reads: the staging host's PATH: `kubectl` 1.26+, `helm` 3.12+, `helmfile` 0.162+ \
                 with the `helm-diff` plugin, `jq` 1.6+, `ssh-keygen`, `envsubst`, `python3` with \
                 PyYAML; the `staging-host` decision.\n\
                 Pass: every tool present at or above its minimum; observed the versions found.\n\
                 Fail: a tool missing or below its minimum; `helmfile` missing while air-gapped \
                 (setup.sh cannot fetch it); observed names the tool and version; fix: the \
                 install hint.\n\
                 Skip: never.\n\
                 Test: a fixture PATH of stubs; cases: all pass; `helm` 3.11 fails naming the \
                 minimum; `helm-diff` missing fails; a `python3` whose PyYAML import fails fails.",
        run: None,
    },
    Check {
        id: "stage.registry.pull",
        expected: "the registry answers and the images pull",
        detail: "Reads: `hosts.registryHost`; `REGISTRY_PULL_USERNAME` and the pull secret by \
                 source from `setup.env`; the Core and REST references at `versions`; the BFB and \
                 BF4 ISO URLs when the registry serves them.\n\
                 Pass: the registry answers `/v2/`, its certificate chains to the host trust \
                 store or `caSource`, the two images pull (manifest and one layer), the boot \
                 artifacts answer with the expected sizes; observed `registry.site1: TLS trusted, \
                 2 images pull`.\n\
                 Fail: TLS untrusted, 401 with the pull secret, a missing image, an artifact of \
                 the wrong size; observed names the step; fix per step.\n\
                 Skip: when `provider-run-registry-host` is `Not applicable`.\n\
                 Test: a registry container with a self-signed certificate; cases: CA trusted passes; \
                 CA absent fails naming trust; a wrong secret fails with 401; a missing image \
                 fails by name.",
        run: None,
    },
    Check {
        id: "stage.reach.bmcs",
        expected: "every site controller BMC answers from the staging host",
        detail: "Reads: `hosts.siteControllers[].bmc` (and `dpuBmc` with a DPU); \
                 `credentials.bmcRoot` by source.\n\
                 Pass: `GET /redfish/v1/Systems` answers 200 on every BMC with the credentials \
                 within the timeout; observed `3 of 3 BMCs answer; 3 of 3 DPU BMCs answer`.\n\
                 Fail: a BMC not answering, 401, or TLS refusing; observed per BMC with address \
                 and status; fix: the network path or the credential.\n\
                 Skip: never.\n\
                 Test: bmc-mock instances; cases: all answer passes; one address unreachable \
                 fails naming it; 401 fails naming the credential.",
        run: None,
    },
    Check {
        id: "stage.egress.endpoints",
        expected: "the deployment endpoints the decisions require are reachable",
        detail: "Reads: the decisions `staging-host`, `external-registry-access`, `dpf`, \
                 `optional-components`; the endpoints they imply (`nvcr.io`, the chart \
                 repositories setup.sh adds, the DPF repository).\n\
                 Pass: every required endpoint completes a TLS handshake and an HTTP HEAD within \
                 the timeout, directly or through the proxy the decision names; observed `4 \
                 endpoints reachable`.\n\
                 Fail: an endpoint unreachable while the connectivity mode says it should be; \
                 observed per endpoint with the error; fix: the egress rule or the proxy.\n\
                 Skip: when `staging-host` is `Air-gapped with a transfer path` or `Strictly \
                 air-gapped`.\n\
                 Test: the endpoint list derived from the decisions, against a local stub \
                 resolver and HTTP server; cases: `Connected` with all answering passes; one \
                 refused fails by name; air-gapped skips; `Proxied` goes through the proxy \
                 variable.",
        run: None,
    },
    Check {
        id: "stage.checkouts.state",
        expected: "the infra-controller checkout at the release tag with nv-rms populated at the recorded commit and doca-platform at its pin",
        detail: "Reads: the infra-controller checkout (`helm-prereqs/` present, tag), the nv-rms \
                 submodule (populated, clean, at the recorded commit, or `NICO_RMS_CHART` parsing \
                 as a chart at `versions.nvRms`), the doca-platform clone at \
                 `versions.docaPlatform` with its `.git`; `versions`; the decisions `rms`, \
                 `rms-chart-source`, `dpf`.\n\
                 Pass: all three as stated; observed `infra-controller v2026.10.15; nv-rms at \
                 <sha>; doca-platform v26.4.0`.\n\
                 Warn: a dirty working tree.\n\
                 Fail: a checkout at another tag, the submodule empty or at another commit, the \
                 DPF clone missing; fix: `git checkout` or `git submodule update --init`.\n\
                 Skip: the nv-rms row when `rms` is `Not applicable`; the doca-platform row when \
                 `dpf` is `Skip`.\n\
                 Test: temporary git repositories with a submodule; cases: all pass; an empty \
                 submodule fails naming it; `NICO_RMS_CHART` pointing at a chart of the right \
                 version passes; a wrong doca tag fails naming both.",
        run: None,
    },
    Check {
        id: "stage.charts.reachable",
        expected: "the prerequisite chart repositories answer from upstream, the mirror or the pre-staged archives per the connectivity mode",
        detail: "Reads: the chart repositories setup.sh and helmfile add (cert-manager, \
                 external-secrets, Vault, postgres-operator, MetalLB, the NICo OCI charts); the \
                 `staging-host` decision; the mirror or archive directory when air-gapped.\n\
                 Pass: `Connected`: each repository index answers; with a transfer path: the \
                 mirror answers; strictly air-gapped: every chart `versions` names present as an \
                 archive at its version; observed `6 repositories answer` or `6 archives \
                 present`.\n\
                 Fail: a repository or archive missing; observed by name and version; fix: mirror \
                 or stage it.\n\
                 Skip: never; the connectivity mode selects which form runs.\n\
                 Test: a local index stub plus an archive directory; cases: `Connected` with all \
                 answering passes; one index 404 fails; air-gapped with one archive missing fails \
                 by name; an archive at another version fails naming both.",
        run: None,
    },
    Check {
        id: "stage.reach.ssh",
        expected: "SSH to every site controller with the named credentials",
        detail: "Reads: `hosts.siteControllers`, `hosts.stagingHost.sshUser`, the SSH key or \
                 agent; each controller's OS address from the control-plane prefix.\n\
                 Pass: an SSH session runs `true` on every controller within the timeout; \
                 observed `3 of 3 controllers reachable as nico`.\n\
                 Fail: a controller refusing, timing out or rejecting the key; observed per host; \
                 fix: the key or the path.\n\
                 Skip: never. A refused connection does not prove an absent OS (sshd may be off), \
                 so every refusal is reported; before the OS is installed the provider runs the \
                 host checklist, not this one.\n\
                 Test: a local sshd container; cases: key accepted passes; a wrong key fails \
                 naming auth; an unreachable host fails naming the timeout; all refused fails \
                 naming every host.",
        run: None,
    },
    Check {
        id: "stage.reach.mh-oob-gateways",
        expected: "this host reaches the gateway of every managed-host OOB segment",
        detail: "Reads: each `network.segments.managedHostBmc` gateway (the BMC and the DPU OOB \
                 port of every managed host are served through it); `ping -c 3 -W 2` on the host \
                 `nico-pre` runs on, usually the staging host. One reply is enough.\n\
                 Pass: every gateway answers; observed `this host reaches the gateway of every \
                 managed-host OOB segment (2 gateways)`.\n\
                 Warn: a gateway that does not answer and says nothing (ICMP may be filtered \
                 there); fix: allow echo from this host, or check the path another way.\n\
                 Fail: no route, or a router on the way answers \"unreachable\"; observed names \
                 the gateway, its segment and ping's words; fix: this host's route toward the \
                 segment, or the ToR's advertisement of its prefix.\n\
                 Skip: no `managedHostBmc` segment is stated. No `ping` on this host is an \
                 error, not a pass.\n\
                 It needs no Core, so a run without a scope runs it, and `--scope core-installed` \
                 includes it with the two checks that do need Core.\n\
                 It shows what this host can reach, not what a host inside the segment can; the \
                 site controllers' view of the same gateways is `fabric.bmc-segments.gateway`.\n\
                 Test: the verdict over each way a gateway can answer (answers, silent, \
                 unreachable, no `ping`, no segment), over a stand-in `ssh` that is this host.",
        run: Some(mh_oob_gateways::run),
    },
    Check {
        id: "stage.reach.api",
        expected: "this host reaches the API VIP and the service there accepts a TLS handshake",
        detail: "Reads: `network.serviceVips.api`; the external gRPC port of the `nico-api` \
                 Service (443, or `nico-api.externalService.port` in the Core values); one \
                 `python3` program on the host `nico-pre` runs on connects to it and completes a \
                 TLS handshake offering `h2`, without verifying the certificate.\n\
                 Pass: the connection and the handshake succeed; observed `this host connects to \
                 10.10.126.208:443, where the API VIP is, and the service accepts a TLS handshake \
                 (negotiated protocol h2, certificate not verified)`. A TLS service, not \
                 proof that it is the NICo API: the protocol it selects is the only hint.\n\
                 Fail: no connection (refused, no route, timed out), or a connection with no TLS \
                 handshake (another service holds the address, or the port is not the external \
                 gRPC port); observed names the address, the port and the reason; fix: this \
                 host's route to the VIP, a firewall, MetalLB holding the VIP, that `nico-api` is \
                 deployed.\n\
                 Skip: never. No `python3` on this host is an error, not a pass. Run without \
                 `--scope core-installed` it is deferred (before `setup.sh` phase 6 nothing holds \
                 the VIP).\n\
                 It shows what this host sees, not what a DPU sees: that is \
                 `ingest.mh-dpu-oob.api` (planned for v2.7).\n\
                 Test: the program's output read in each case (handshake, refused, handshake \
                 refused, no `python3`, unreadable); the script carries the address and the port; \
                 the whole check over a stand-in `ssh` that is this host.",
        run: Some(api::run),
    },
    Check {
        id: "stage.dhcp.relay-path",
        expected: "each managed-host segment's relay acts on a routed DHCP request addressed to its gateway and forwards it to the NICo DHCP server with the segment's gateway as the relay address",
        detail: "Reads: each `network.segments.managedHostBmc` gateway; `serviceVips.dhcp`. From \
                 this host, with `python3` (standard library only; it uses source port 68 when it \
                 may and any port when not), one client-style DHCPDISCOVER goes to each gateway on \
                 UDP 67 (hops 0, no relay address, no Option 82), from its own locally \
                 administered MAC and with a vendor class (option 60) that is not valid UTF-8, \
                 turning bad at an index of its own for each gateway. A \
                 gateway that forwards it as a relay sends it on to the DHCP server, whose hook \
                 rejects it before it calls the API and logs \"Invalid UTF-8 byte string for \
                 vendor_class\" with that index; nothing is allocated and no interface is \
                 created. A line with the packet's index in the `nico-dhcp` pod's log in \
                 the namespace `site.namespace` names (default `nico-system`; read with `kubectl` on \
                 the first site controller that can list \
                 the pods, counted before each packet and after it, both from one instant: a \
                 minute before the first read, by the controller's clock) shows that this packet \
                 arrived.\n\
                 Requires: each relay acts on a routed request addressed to its gateway and keeps \
                 the segment's gateway as the relay address. A relay that acts only on requests \
                 arriving on its VLAN interface cannot pass, whatever the state of the path.\n\
                 Pass: a positive validation that every gateway forwarded the request and the \
                 forward path to a NICo DHCP pod works; every packet left its line; observed `2 gateways forwarded a \
                 routed DHCP request to a NICo DHCP pod (managedHostBmc[dc1-m01-ipmitor-01] \
                 10.10.250.1, managedHostBmc[dc1-m02-ipmitor-01] 10.10.250.129); the address a \
                 gateway relays to is not seen, the configured one is 10.10.126.194; logs read \
                 from sc1`. The line shows that a `nico-dhcp` pod received the packet, not which \
                 address the gateway sent it to: a gateway still relaying to an old address that \
                 reaches the same pods passes. A pass does not validate the return path or show \
                 which address the relay forwarded the request to.\n\
                 Warn: a gateway's packet left no line; observed names the gateways and says \
                 the path is not validated. This may be a false negative, not a site failure: the \
                 gateway may not act on routed requests, or its path to the DHCP server is broken; \
                 the check cannot tell which; fix: \
                 make the gateway of each managed-host segment forward a DHCP request that \
                 arrives as a routed packet to the DHCP server, with its own address as the relay \
                 address, or check the path from a host in the segment.\n\
                 Fail: no `nico-dhcp` pod exists.\n\
                 Skip: `serviceVips.dhcp` is an IPv6 address; no site controller stated; no \
                 `managedHostBmc` segment with an IPv4 gateway. Run without `--scope \
                 core-installed` it is deferred (before `setup.sh` phase 6 there is no DHCP \
                 server). No controller that can run `kubectl`, or a host without `python3` or \
                 that cannot send the packet, is an error, not a pass.\n\
                 The contract it tests: the gateway of each managed-host segment is reachable \
                 from the host the tool runs on and forwards a DHCP request that arrives as a \
                 routed packet to the DHCP server. Nothing is sent back to the sender, so it says \
                 nothing about the path from the DHCP server back to the gateway, and the relay \
                 address and Option 82 the gateway adds are not seen. The packet's own index ties \
                 the line to it, so other DHCP traffic does not count for a gateway; a pod restart \
                 or a log rotation between the send and the read can still hide the line. The marker \
                 is not unique to a run: two runs against the same DHCP server at the same moment \
                 that picked the same marker (one in 200) could count each other's line, so run \
                 one at a time.\n\
                 Test: the sender run here against a local socket (relay and client addresses \
                 zero, hops 0, the MAC, the vendor class, no Option 82); the whole check over a \
                 stand-in `ssh` with each outcome (all forwarded, none, one of two, no DHCP pod, \
                 no `python3`) and the order of the sends.",
        run: Some(dhcp_relay_path::run),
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

    const STAGED: &str = "stage.dhcp.relay-path";

    /// Without a scope the checks that need Core are one deferred result each, naming the scope
    /// and the stage; the others run as before (here not written yet, or skipped by name when
    /// they would run a process on this host).
    #[test]
    fn a_run_without_a_scope_defers_the_staged_checks() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let skip = vec!["stage.reach.mh-oob-gateways".to_string()];
            let rows = with_test_scope(None, || run(ctx, &[], &skip));
            assert_eq!(rows.len(), CHECKS.len() - 1);
            for r in &rows {
                if Scope::staged_for(&r.id).is_some() {
                    assert_eq!(r.status, Status::Skip, "{}", r.id);
                    assert_eq!(
                        r.observed,
                        "deferred: needs --scope core-installed (after setup.sh phase 6, with Core deployed)"
                    );
                } else {
                    assert_eq!(
                        (r.status, r.observed.as_str()),
                        (Status::Warn, "not implemented yet"),
                        "{}",
                        r.id
                    );
                }
            }
            assert_eq!(
                Scope::CoreInstalled.checks(),
                ["stage.dhcp.relay-path", "stage.reach.api"]
            );
        });
    }

    /// With `core-installed` only its checks run (`stage.dhcp.relay-path` over an `ssh` that
    /// always fails, so it answers with an error and no packet leaves this host; the other is
    /// skipped by name); the rest are deferred, naming the scope. `--only` naming a check the run
    /// leaves out is an error that says so.
    #[test]
    fn the_core_scope_runs_its_checks_only() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let failing = Runner::default().with_ssh_program("false");
            // The API check and the OOB gateway check (which pings from this host) are skipped by
            // name so no process leaves it.
            let skip = vec!["stage.reach.api".to_string(), MH_OOB_GATEWAYS.to_string()];
            let rows = probe::with_test_runner(failing.clone(), || {
                with_test_scope(Some(Scope::CoreInstalled), || run(ctx, &[], &skip))
            });
            assert_eq!(rows.len(), CHECKS.len() - 2);
            for r in &rows {
                if r.id == STAGED {
                    assert_eq!(r.status, Status::Error, "{r:?}");
                } else {
                    assert_eq!(r.status, Status::Skip, "{}", r.id);
                    assert_eq!(r.observed, "deferred: outside --scope core-installed");
                }
            }

            let only = vec![STAGED.to_string()];
            let rows = with_test_scope(None, || run(ctx, &only, &[]));
            assert_eq!(ids(&rows), [STAGED]);
            assert_eq!(rows[0].status, Status::Error);
            assert!(
                rows[0]
                    .fix
                    .as_deref()
                    .is_some_and(|f| f.contains("--scope core-installed")),
                "{rows:?}"
            );

            let other = vec!["stage.reach.ssh".to_string()];
            let rows = with_test_scope(Some(Scope::CoreInstalled), || run(ctx, &other, &[]));
            assert_eq!(rows[0].status, Status::Error);
            assert_eq!(rows[0].observed, "outside --scope core-installed");

            // `all` leaves nothing out: the staged check runs.
            let rows = probe::with_test_runner(failing, || {
                with_test_scope(Some(Scope::All), || run(ctx, &only, &[]))
            });
            assert_eq!(ids(&rows), [STAGED]);
            assert_eq!(rows[0].status, Status::Error);
            assert!(!rows[0].observed.contains("--scope"), "{rows:?}");
        });
    }

    /// An unknown `--skip` id, and an id named in both `--only` and `--skip`, are reported even
    /// when `--only` names a check the scope leaves out.
    #[test]
    fn argument_errors_are_found_whatever_the_scope_leaves_out() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let only = vec![STAGED.to_string()];
            let skip = vec!["stage.typo".to_string()];
            let rows = with_test_scope(None, || run(ctx, &only, &skip));
            let observed: Vec<(&str, &str)> = rows
                .iter()
                .map(|r| (r.id.as_str(), r.observed.as_str()))
                .collect();
            assert!(
                observed.contains(&("stage.typo", "unknown check id")),
                "{observed:?}"
            );
            // The out-of-scope id is answered once, as before.
            assert_eq!(
                rows.iter().filter(|r| r.id == STAGED).count(),
                1,
                "{rows:?}"
            );

            let both = vec![STAGED.to_string()];
            let rows = with_test_scope(None, || run(ctx, &both, &both));
            assert!(
                rows.iter()
                    .any(|r| r.id == STAGED && r.observed == "named in both --only and --skip"),
                "{rows:?}"
            );
        });
    }

    /// The OOB gateway check needs no Core: a run without a scope does not defer it, and the
    /// post-Core run includes it with the two staged checks, three in all.
    #[test]
    fn the_oob_gateway_check_runs_without_a_scope_and_in_the_core_scope() {
        assert_eq!(Scope::staged_for(MH_OOB_GATEWAYS), None);
        assert!(!is_outside(None, MH_OOB_GATEWAYS));
        assert!(Scope::CoreInstalled.includes(MH_OOB_GATEWAYS));
        assert!(!is_outside(Some(Scope::CoreInstalled), MH_OOB_GATEWAYS));
        let in_scope: Vec<&str> = CHECKS
            .iter()
            .map(|c| c.id)
            .filter(|id| Scope::CoreInstalled.includes(id))
            .collect();
        assert_eq!(
            in_scope,
            [
                "stage.reach.mh-oob-gateways",
                "stage.reach.api",
                "stage.dhcp.relay-path"
            ]
            .iter()
            .copied()
            .filter(|id| in_scope.contains(id))
            .collect::<Vec<_>>()
        );
        assert_eq!(in_scope.len(), 3, "{in_scope:?}");
    }
}
