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

//! `fabric.dpf.cluster-vip`: with the DPF operator installed, the endpoint the DPU cluster is
//! joined at answers from a site controller.
//!
//! The DPU cluster's control plane is a Kamaji `TenantControlPlane` whose address is the
//! `DPUCluster`'s keepalived VIP and whose port is the NodePort of the `kube-apiserver` port of
//! the Service named like the `DPUCluster`, not 6443. The DPU's `kubeadm join` goes to that
//! `<VIP>:<NodePort>`. Both are read from the cluster with `kubectl` on a site controller, then
//! a TLS handshake to `https://<VIP>:<NodePort>/version` is made from the first site controller
//! (that a DPU reaches it is an `ingest` check), with the certificate not verified: any HTTP answer
//! (the API server answers an anonymous request 401 or 403) shows the endpoint is reached and
//! speaks TLS.

use std::net::IpAddr;

use eyre::eyre;

use super::bfb_registry::{failure, parse_reply};
use super::frr::deferred_note;
use super::kube::{self, NAMESPACE, Value};
use super::vantage::vantages;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// Seconds `curl` waits to connect, and at most for the request.
const CONNECT: &str = "5";
const MAX_TIME: &str = "15";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    if !ctx.decided("dpf", "Install") {
        return Ok(Outcome::Skip(
            "`dpf` is not `Install`: no DPU joins a DPF cluster".to_string(),
        ));
    }
    check(ctx.sd, &probe::shared())
}

/// The script a site controller runs: the `DPUCluster`'s name, its VIP, and the NodePort of the
/// Service of that name, each under a `@@nico-pre:` line with the exit status of `kubectl`. The
/// list is read once, and the VIP and the NodePort are read only for the one cluster in it, so
/// the count, the name and the endpoint are of one answer.
fn read_script() -> String {
    kube::prelude()
        + "echo '@@nico-pre:names@@'; k dpucluster -o jsonpath='{.items[*].metadata.name}'\n\
           set -- $out; name=; [ \"$st\" = 0 ] && [ \"$#\" = 1 ] && name=$1\n\
           if [ -n \"$name\" ]; then\n\
           echo '@@nico-pre:vip@@'; k dpucluster \"$name\" -o jsonpath='{.spec.clusterEndpoint.keepalived.vip}'\n\
           echo '@@nico-pre:port@@'; k svc \"$name\" -o jsonpath='{.spec.ports[?(@.name==\"kube-apiserver\")].nodePort}'\n\
           fi\n"
}

/// What the cluster says about the DPU cluster's endpoint.
#[derive(Debug, Clone, PartialEq)]
struct Cluster {
    /// The names of the `DPUCluster`s, space separated.
    names: String,
    vip: Value,
    port: Value,
}

/// Reads the cluster from one site controller. A controller that cannot list the `DPUCluster`s
/// (no `kubectl`, no kubeconfig, no such resource) is unreadable: another one may answer.
fn read_cluster(runner: &Runner, target: &Target) -> Result<Cluster, String> {
    let sections = kube::read(runner, target, &read_script())?;
    let names = kube::value(&sections, "names")
        .map_err(|e| format!("cannot list the DPUClusters with kubectl: {e}"))?;
    Ok(Cluster {
        names,
        vip: kube::value(&sections, "vip"),
        port: kube::value(&sections, "port"),
    })
}

/// Why this controller could not read what the endpoint needs, when it could not (a read that
/// failed, as against a field that is empty or missing): another controller may answer.
fn unreadable(c: &Cluster) -> Option<String> {
    if c.names.split_whitespace().count() != 1 {
        return None;
    }
    let vip = match &c.vip {
        Err(e) if !kube::is_missing(e) => {
            return Some(format!("the DPUCluster cannot be read: {e}"));
        }
        Err(_) => return None,
        Ok(vip) => vip,
    };
    if vip.parse::<IpAddr>().is_err() {
        return None;
    }
    c.port
        .as_ref()
        .err()
        .filter(|e| !kube::is_missing(e))
        .map(|e| format!("the Service of the DPUCluster cannot be read: {e}"))
}

/// The endpoint the DPU joins at, or why there is none.
fn endpoint(c: &Cluster) -> Result<String, String> {
    let names: Vec<&str> = c.names.split_whitespace().collect();
    match names.as_slice() {
        [] => return Err(format!("no DPUCluster in {NAMESPACE}")),
        [_] => {}
        many => {
            return Err(format!(
                "more than one DPUCluster ({}): this check reads one",
                many.join(", ")
            ));
        }
    }
    let vip = c
        .vip
        .as_ref()
        .map_err(|e| format!("the DPUCluster cannot be read: {e}"))?;
    let vip: IpAddr = vip.parse().map_err(|_| {
        if vip.is_empty() {
            "the DPUCluster has no keepalived VIP (clusterEndpoint.keepalived.vip)".to_string()
        } else {
            format!("the DPUCluster's VIP `{vip}` is not an address")
        }
    })?;
    let port = c
        .port
        .as_ref()
        .map_err(|e| format!("the Service of the DPUCluster cannot be read: {e}"))?;
    let port: u16 = match port.parse() {
        Ok(p) if p > 0 => p,
        _ => {
            return Err(format!(
                "the Service of the DPUCluster has no kube-apiserver NodePort (`{port}`)"
            ));
        }
    };
    Ok(match vip {
        IpAddr::V4(v) => format!("https://{v}:{port}"),
        IpAddr::V6(v) => format!("https://[{v}]:{port}"),
    })
}

/// The script the site controller runs: the certificate is not verified, the handshake is the test.
/// `--noproxy '*'`: the result measures the route from this controller, not a proxy's.
fn probe_script(endpoint: &str) -> String {
    format!(
        "curl -q -sS -k --noproxy '*' -o /dev/null -w 'code=%{{http_code}}\\n' --connect-timeout {CONNECT} --max-time {MAX_TIME} '{endpoint}/version' 2>&1; echo \"status=$?\"\n"
    )
}

fn check(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
    let controllers = &sd.hosts.site_controllers;
    if controllers.is_empty() {
        return Ok(Outcome::Skip("no site controller stated".to_string()));
    }
    let (vantages, deferred) = vantages(sd);
    let Some(admin) = vantages.into_iter().find(|v| v.admin) else {
        return Ok(Outcome::Skip(format!(
            "no vantage point stated: {}",
            deferred.join(", ")
        )));
    };
    let mut unread = Vec::new();
    let mut found = None;
    for sc in controllers {
        match read_cluster(runner, &Target::Ssh(sc.host_name.clone())) {
            Ok(c) => match unreadable(&c) {
                None => {
                    found = Some((sc.host_name.as_str(), c));
                    break;
                }
                Some(why) => unread.push(format!("{}: {why}", sc.host_name)),
            },
            Err(e) => unread.push(format!("{}: {e}", sc.host_name)),
        }
    }
    let Some((from, cluster)) = found else {
        return Err(eyre!(
            "could not read the DPU cluster's endpoint from {}",
            unread.join("; ")
        ));
    };
    let url = match endpoint(&cluster) {
        Ok(u) => u,
        Err(why) => {
            return Ok(Outcome::Fail {
                observed: format!("{from}: {why}"),
                fix: "the DPF cluster manager creates the DPUCluster's control plane and its \
                      Service: check the DPUCluster's conditions and the kamaji-cluster-manager \
                      pods in dpf-operator-system"
                    .to_string(),
            });
        }
    };
    let out = runner
        .run(&admin.target, &["sh", "-c", &probe_script(&url)], None)
        .map_err(|e| eyre!("could not reach {} to probe {url}: {e}", admin.name))?;
    let reply = parse_reply(&out.stdout_text());
    if out.status == 127 || reply.status == 127 {
        return Err(eyre!("{}: `curl` is not installed there", admin.name));
    }
    let note = deferred_note(
        &deferred
            .iter()
            .map(|d| d.to_string())
            .collect::<Vec<String>>(),
    );
    match (reply.status, reply.code) {
        (0, Some(code)) => Ok(Outcome::Pass(format!(
            "{} reaches {url}: TLS completes, the API server answered {code}; endpoint read from {from}{note}",
            admin.name
        ))),
        (0, None) => Ok(Outcome::Fail {
            observed: format!(
                "{}: no HTTP status in the answer from {url}{note}",
                admin.name
            ),
            fix: "what answers at the endpoint is not an API server".to_string(),
        }),
        _ => Ok(Outcome::Fail {
            observed: format!("{}: {} ({url}){note}", admin.name, failure(&reply)),
            fix: "the route from the DPU network to the VIP (a keepalived address on a \
                  control-plane node, joined at its NodePort), keepalived not holding the VIP, \
                  or a firewall closing the NodePort range (30000-32767 by default)"
                .to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::frr::{Sections, fixture_section};
    use crate::checklists::fabric::kube::value;
    use crate::fixture::Example;

    /// What curl 8.14 printed for the request this check makes (captured in a container against a
    /// local TLS server with a self-signed certificate that answers 401): an answer, a plain HTTP
    /// port, a refused connection and a timeout, each followed by the exit status.
    const REAL: &str = include_str!("fixtures/curl-dpu-cluster-linux.txt");

    fn real(heading: &str) -> String {
        fixture_section(REAL, heading)
    }

    /// Real `curl` output read: any HTTP code with status 0 is an answer; a port that does not
    /// speak TLS is exit 35 with curl's words; refused and timed out are 7 and 28.
    #[test]
    fn real_curl_output_is_read() {
        let ok = parse_reply(&real("answered 401"));
        assert_eq!((ok.status, ok.code), (0, Some(401)));
        let plain = parse_reply(&real("plain http port"));
        assert_eq!((plain.status, plain.code), (35, None));
        assert!(
            failure(&plain).starts_with("the TLS handshake failed: TLS connect error"),
            "{}",
            failure(&plain)
        );
        assert_eq!(parse_reply(&real("refused")).status, 7);
        assert_eq!(parse_reply(&real("timeout")).status, 28);
    }

    /// `kubectl`'s output for the reads, as `jsonpath` prints a bare value (written by hand: no
    /// DPF cluster was available to capture it).
    fn cluster(names: &str, vip: &str, port: &str) -> String {
        format!(
            "@@nico-pre:names@@\n{names}\nstatus=0\n@@nico-pre:vip@@\n{vip}\nstatus=0\n@@nico-pre:port@@\n{port}\nstatus=0\n"
        )
    }

    /// The endpoint is the VIP and the NodePort of the Service; what is missing, not an address
    /// or ambiguous says what.
    #[test]
    fn the_endpoint_comes_from_the_cluster() {
        let c = |names: &str, vip: Value, port: Value| Cluster {
            names: names.to_string(),
            vip,
            port,
        };
        let ok = |s: &str| Ok(s.to_string());
        let err = |s: &str| Err(s.to_string());
        let one = "carbide-dpf-cluster";
        let cases = [
            (
                "VIP and NodePort",
                c(one, ok("10.10.126.204"), ok("31342")),
                Ok("https://10.10.126.204:31342"),
            ),
            (
                "an IPv6 VIP",
                c(one, ok("fd00:10::204"), ok("31342")),
                Ok("https://[fd00:10::204]:31342"),
            ),
            (
                "no DPUCluster",
                c("", ok(""), ok("")),
                Err("no DPUCluster in dpf-operator-system"),
            ),
            (
                "two DPUClusters",
                c("a b", ok("10.0.0.1"), ok("1")),
                Err("more than one DPUCluster (a, b): this check reads one"),
            ),
            (
                "no VIP",
                c(one, ok(""), ok("31342")),
                Err("the DPUCluster has no keepalived VIP (clusterEndpoint.keepalived.vip)"),
            ),
            (
                "a VIP that is not an address",
                c(one, ok("vip.example"), ok("31342")),
                Err("the DPUCluster's VIP `vip.example` is not an address"),
            ),
            (
                "the DPUCluster cannot be read",
                c(one, err("forbidden"), ok("31342")),
                Err("the DPUCluster cannot be read: forbidden"),
            ),
            (
                "no Service",
                c(
                    one,
                    ok("10.10.126.204"),
                    err("services \"carbide-dpf-cluster\" not found"),
                ),
                Err(
                    "the Service of the DPUCluster cannot be read: services \"carbide-dpf-cluster\" not found",
                ),
            ),
            (
                "no kube-apiserver port",
                c(one, ok("10.10.126.204"), ok("")),
                Err("the Service of the DPUCluster has no kube-apiserver NodePort (``)"),
            ),
            (
                "a NodePort of 0 is none",
                c(one, ok("10.10.126.204"), ok("0")),
                Err("the Service of the DPUCluster has no kube-apiserver NodePort (`0`)"),
            ),
        ];
        for (name, cluster, want) in cases {
            assert_eq!(
                endpoint(&cluster),
                want.map(str::to_string).map_err(str::to_string),
                "{name}"
            );
        }
    }

    /// The probe script is the request the check means: not verifying the certificate, the
    /// timeouts, and the endpoint quoted.
    #[test]
    fn the_probe_script_is_what_the_check_means() {
        let p = probe_script("https://10.10.126.204:31342");
        assert!(
            p.contains("curl -q -sS -k --noproxy '*' -o /dev/null -w 'code=%{http_code}\\n' --connect-timeout 5 --max-time 15 'https://10.10.126.204:31342/version'"),
            "{p}"
        );
    }

    /// The read script run here with a stand-in `kubectl`: the name read first is the one the
    /// next two reads ask for, the Service is asked for the `kube-apiserver` port, and a read
    /// that fails carries its status.
    #[test]
    fn the_read_script_asks_for_the_clusters_own_name() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args");
        probe::write_script(
            &dir.path().join("kubectl"),
            &format!(
                "echo \"ARGS: $*\" >> {}\ncase \"$*\" in\n  *'get dpucluster -o'*) printf 'carbide-dpf-cluster' ;;\n  *'get dpucluster carbide-dpf-cluster'*) printf 10.10.126.204 ;;\n  *'get svc carbide-dpf-cluster'*) echo 'Error from server (NotFound): services \"carbide-dpf-cluster\" not found' >&2; exit 1 ;;\nesac",
                log.display()
            ),
        );
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(read_script())
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .output()
            .unwrap();
        let sections = Sections::parse(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(
            value(&sections, "names"),
            Ok("carbide-dpf-cluster".to_string())
        );
        assert_eq!(value(&sections, "vip"), Ok("10.10.126.204".to_string()));
        assert_eq!(
            value(&sections, "port"),
            Err(
                "Error from server (NotFound): services \"carbide-dpf-cluster\" not found"
                    .to_string()
            )
        );
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(
            args.contains("ARGS: -n dpf-operator-system get svc carbide-dpf-cluster -o jsonpath={.spec.ports[?(@.name==\"kube-apiserver\")].nodePort}"),
            "{args}"
        );
    }

    /// A stand-in `ssh`: a controller read prints `kubectl_out`, any other command is the probe
    /// and prints `probe_out`; `sc1_out`, when given, is what the read on `sc1` prints.
    fn site(
        dir: &std::path::Path,
        sc1_out: Option<&str>,
        kubectl_out: &str,
        probe_out: &str,
    ) -> Runner {
        let path = dir.join("ssh");
        let sc1 = sc1_out.map_or(String::new(), |o| {
            format!("  *sc1*kubectl*) cat <<'NICO_EOF'\n{o}\nNICO_EOF\n;;\n")
        });
        probe::write_script(
            &path,
            &format!(
                "case \"$*\" in\n{sc1}  *kubectl*) cat <<'NICO_EOF'\n{kubectl_out}\nNICO_EOF\n;;\n  *) cat <<'NICO_EOF'\n{probe_out}\nNICO_EOF\n;;\nesac\nprintf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example: the site controller reaches the endpoint the cluster
    /// gives; a refused connection, a port without TLS and a timeout fail naming the vantage
    /// point and the endpoint; a cluster with no Service fails; a controller that cannot run
    /// `kubectl` is passed over for the next one, and none that can is an error.
    #[test]
    fn the_check_probes_the_endpoint_from_the_admin_probe_host() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let k = cluster("carbide-dpf-cluster", "10.10.126.204", "31342");
            let url = "https://10.10.126.204:31342";

            let outcome = check(ctx.sd, &site(dir.path(), None, &k, &real("answered 401"))).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with(&format!(
                    "site controller sc1 reaches {url}: TLS completes, the API server answered 401; endpoint read from sc1"
                )),
                "{text}"
            );

            for (heading, want) in [
                ("plain http port", "the TLS handshake failed: TLS connect error"),
                ("refused", "connection refused or the host is unreachable: Failed to connect"),
                ("timeout", "timed out: Connection timed out"),
            ] {
                let outcome = check(ctx.sd, &site(dir.path(), None, &k, &real(heading))).unwrap();
                let Outcome::Fail { observed, fix } = &outcome else {
                    panic!("{heading}: {outcome:?}")
                };
                assert!(
                    observed.starts_with(&format!("site controller sc1: {want}"))
                        && observed.contains(&format!("({url})")),
                    "{heading}: {observed}"
                );
                assert!(fix.contains("NodePort range"), "{fix}");
            }

            // No Service: the control plane is not created.
            let none = "@@nico-pre:names@@\ncarbide-dpf-cluster\nstatus=0\n@@nico-pre:vip@@\n10.10.126.204\nstatus=0\n@@nico-pre:port@@\nError from server (NotFound): services \"carbide-dpf-cluster\" not found\nstatus=1\n";
            let outcome = check(ctx.sd, &site(dir.path(), None, none, &real("answered 401"))).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.starts_with("sc1: the Service of the DPUCluster cannot be read: Error from server (NotFound)"),
                "{observed}"
            );

            // `sc1` has no `kubectl`: `sc2` is asked and named.
            let missing = "@@nico-pre:names@@\nsh: 1: kubectl: not found\nstatus=127\n";
            let outcome =
                check(ctx.sd, &site(dir.path(), Some(missing), &k, &real("answered 401"))).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(text.contains("endpoint read from sc2"), "{text}");

            // No controller can: an error.
            let err = check(ctx.sd, &site(dir.path(), None, missing, &real("answered 401")))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("sc1: cannot list the DPUClusters with kubectl: sh: 1: kubectl: not found")
                    && err.contains("sc3:"),
                "{err}"
            );
        });
    }

    /// The whole of `run`; without `dpf` `Install` the check skips; with no site controller it
    /// skips naming what is missing; a site controller without `curl` is an error.
    #[test]
    fn skips_and_a_probe_host_without_curl() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let k = cluster("carbide-dpf-cluster", "10.10.126.204", "31342");
            let outcome =
                probe::with_test_runner(site(dir.path(), None, &k, &real("answered 401")), || {
                    run(ctx).unwrap()
                });
            assert!(matches!(outcome, Outcome::Pass(_)), "{outcome:?}");
            let err = check(
                ctx.sd,
                &site(dir.path(), None, &k, "sh: 1: curl: not found\nstatus=127"),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("`curl` is not installed there"), "{err}");
        });
        // `dpf` pinned to Skip: no DPU joins a DPF cluster.
        let example = Example::new();
        example.splice("site-def.yaml", "  # dpf: Install", "  dpf: Skip");
        let outcome = example.run(run);
        assert!(
            matches!(&outcome, Outcome::Skip(w) if w.contains("`dpf` is not `Install`")),
            "{outcome:?}"
        );
    }

    /// A read this controller was refused is another controller's to make; a resource that is not
    /// there, or a field that is empty, is the answer.
    #[test]
    fn a_refused_read_passes_the_controller_over() {
        let forbidden: Value =
            Err("Error from server (Forbidden): services is forbidden".to_string());
        let missing: Value = Err("Error from server (NotFound): not found".to_string());
        let ok = |v: &str| -> Value { Ok(v.to_string()) };
        let cluster = |names: &str, vip: &Value, port: &Value| Cluster {
            names: names.to_string(),
            vip: vip.clone(),
            port: port.clone(),
        };
        assert!(
            unreadable(&cluster("c", &forbidden, &ok("")))
                .unwrap()
                .contains("DPUCluster cannot be read")
        );
        assert!(
            unreadable(&cluster("c", &ok("10.0.0.4"), &forbidden))
                .unwrap()
                .contains("Service of the DPUCluster cannot be read")
        );
        assert_eq!(unreadable(&cluster("c", &ok("10.0.0.4"), &missing)), None);
        assert_eq!(unreadable(&cluster("c", &ok(""), &forbidden)), None);
        assert_eq!(unreadable(&cluster("", &forbidden, &forbidden)), None);
        assert_eq!(unreadable(&cluster("c d", &forbidden, &forbidden)), None);
    }
}
