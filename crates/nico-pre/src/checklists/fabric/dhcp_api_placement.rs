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
//! `fabric.dhcp.api-placement`: the NICo DHCP pods and the NICo API endpoints do not all share a
//! node, so the path `fabric.dhcp.api-path` tests from a DHCP pod to the API can cross the pod
//! network between nodes.
//!
//! A DHCP pod reaches the API through the `nico-api` Service. When every ready endpoint of that
//! Service is on the node of the DHCP pod, the path never leaves the node, and a fault in the pod
//! network between nodes (an overlay that does not carry the traffic, an MTU, a firewall) stays
//! hidden until a reschedule puts the pods on different nodes. The check reads where the DHCP pods
//! run and the nodes of the Service's ready endpoints, not of every running pod: a pod that is
//! not ready serves nothing. When every ready endpoint is remote the path crosses nodes; when some
//! are on the DHCP pod's node a request can still be served locally, and the check says the path
//! can cross nodes, not that it did. When none is remote it prints how to make one.
//!
//! The check only reads: it never moves a pod.

use std::collections::BTreeSet;

use eyre::eyre;

use super::kube;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::{Namespace, SiteController, SiteDef};

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    check(ctx.sd, &probe::shared())
}

/// The script a site controller runs: the pods of `namespace` with their node and phase, then
/// the nodes of the Service's ready endpoints, then the nodes of the cluster with whether each can
/// take a pod. The Service is `nico-api`, or `carbide-api` where the legacy name is used. The
/// endpoints are what `kubectl` prints on stdout, never its warnings or errors: a message about a
/// Service that is not there, or a deprecation notice, is not a node. A failure reports the first
/// line of the error instead.
fn script(namespace: &Namespace) -> String {
    format!(
        "out=$(kubectl -n {namespace} get pods --no-headers -o custom-columns=NAME:.metadata.name,NODE:.spec.nodeName,PHASE:.status.phase 2>&1); st=$?\n\
         echo '@@nico-pre:pods@@'; printf '%s\\nstatus=%s\\n' \"$out\" \"$st\"\n\
         [ \"$st\" = 0 ] || exit 0\n\
         for svc in nico-api carbide-api; do out=$(kubectl -n {namespace} get endpoints $svc -o jsonpath='{{range .subsets[*].addresses[*]}}{{.nodeName}}{{\"\\n\"}}{{end}}' 2>/dev/null); st=$?; [ \"$st\" = 0 ] && break; done\n\
         [ \"$st\" = 0 ] || out=$(kubectl -n {namespace} get endpoints nico-api 2>&1 >/dev/null | head -n 1)\n\
         echo '@@nico-pre:endpoints@@'; printf '%s\\nstatus=%s\\n' \"$out\" \"$st\"\n\
         out=$(kubectl get nodes --no-headers -o custom-columns=NAME:.metadata.name,UNSCHEDULABLE:.spec.unschedulable 2>&1); st=$?\n\
         echo '@@nico-pre:nodes@@'; printf '%s\\nstatus=%s\\n' \"$out\" \"$st\"\n"
    )
}

/// A running pod and the node it runs on.
#[derive(Debug, Clone, PartialEq)]
struct Pod {
    name: String,
    node: String,
}

/// A node of the cluster and whether it takes new pods (not cordoned).
#[derive(Debug, Clone, PartialEq)]
struct Node {
    name: String,
    schedulable: bool,
}

/// The running pods of the listing `name node phase`, one per line. A pod that is not running (a
/// finished migration job, a pending pod) or has no node yet is left out.
fn parse_pods(text: &str) -> Vec<Pod> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (name, node, phase) = (fields.next()?, fields.next()?, fields.next()?);
            (phase == "Running" && node != "<none>").then(|| Pod {
                name: name.to_string(),
                node: node.to_string(),
            })
        })
        .collect()
}

/// The nodes of the listing `name unschedulable`: a node is schedulable unless it says `true`.
fn parse_nodes(text: &str) -> Vec<Node> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let name = fields.next()?;
            Some(Node {
                name: name.to_string(),
                schedulable: fields.next() != Some("true"),
            })
        })
        .collect()
}

/// The nodes of the ready endpoints, one per line.
fn parse_endpoints(text: &str) -> BTreeSet<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && *l != "<none>")
        .map(str::to_string)
        .collect()
}

fn is_dhcp(pod: &Pod) -> bool {
    pod.name.starts_with("nico-dhcp") || pod.name.starts_with("carbide-dhcp")
}

/// The API server pods, not the pod of its migration job.
fn is_api(pod: &Pod) -> bool {
    (pod.name.starts_with("nico-api-") || pod.name.starts_with("carbide-api-"))
        && !pod.name.contains("-migrate")
}

/// The Deployment a pod belongs to: its name without the two generated suffixes.
fn deployment(pod: &str) -> &str {
    pod.rsplitn(3, '-').nth(2).unwrap_or(pod)
}

/// Runs the script on the first site controller that can list the pods; the controller's name and
/// what it printed. A controller that cannot is passed over, and none that can is an error.
fn read_cluster<'a>(
    runner: &Runner,
    controllers: &'a [SiteController],
    namespace: &Namespace,
) -> Result<(&'a str, super::frr::Sections), String> {
    let script = script(namespace);
    let mut unread = Vec::new();
    for sc in controllers {
        let target = Target::Ssh(sc.host_name.clone());
        match kube::read(runner, &target, &script) {
            Ok(sections) => match (
                kube::value(&sections, "pods"),
                kube::value(&sections, "endpoints"),
            ) {
                (Ok(_), Ok(_)) => return Ok((sc.host_name.as_str(), sections)),
                (Err(e), _) => unread.push(format!(
                    "{}: cannot list the pods with kubectl: {e}",
                    sc.host_name
                )),
                // Kubernetes grants the two reads separately: another controller may have both.
                // The nodes stay optional.
                (Ok(_), Err(e)) => unread.push(format!(
                    "{}: could not read the ready endpoints of the nico-api Service, so placement could not be established: {e}",
                    sc.host_name
                )),
            },
            Err(e) => unread.push(format!("{}: {e}", sc.host_name)),
        }
    }
    Err(format!(
        "could not read the pods from {}",
        unread.join("; ")
    ))
}

fn check(sd: &SiteDef, runner: &Runner) -> eyre::Result<Outcome> {
    let controllers = &sd.hosts.site_controllers;
    if controllers.is_empty() {
        return Ok(Outcome::Skip("no site controller stated".to_string()));
    }
    let namespace = &sd.site.namespace;
    let (from, sections) = read_cluster(runner, controllers, namespace).map_err(|e| eyre!(e))?;
    let pods = kube::value(&sections, "pods").map_err(|e| eyre!(e))?;
    // Where the API serves from is the endpoints' nodes: a running pod that is not ready is not an
    // endpoint. Without them placement cannot be established.
    let endpoints = kube::value(&sections, "endpoints").map_err(|e| {
        eyre!(
            "could not read the ready endpoints of the nico-api service from {from}, so placement could not be established: {e}"
        )
    })?;
    // A node list that cannot be read is not a reason to stop: the pods say where they run.
    let nodes = kube::value(&sections, "nodes")
        .ok()
        .map(|t| parse_nodes(&t));
    Ok(judge(
        &parse_pods(&pods),
        &parse_endpoints(&endpoints),
        nodes.as_deref(),
        from,
        namespace,
    ))
}

/// Judges the running `pods` of `namespace`, the nodes of the `serving` endpoints of the API
/// Service and the `nodes` of the cluster, when known.
fn judge(
    pods: &[Pod],
    serving: &BTreeSet<String>,
    nodes: Option<&[Node]>,
    from: &str,
    namespace: &Namespace,
) -> Outcome {
    let dhcp: Vec<&Pod> = pods.iter().filter(|p| is_dhcp(p)).collect();
    let api: Vec<&Pod> = pods
        .iter()
        .filter(|p| is_api(p) && serving.contains(&p.node))
        .collect();
    if dhcp.is_empty() {
        return Outcome::Fail {
            observed: format!("no running nico-dhcp pod in {namespace} (read from {from})"),
            fix: "deploy Core (`setup.sh` phase 6) and run this again with the DHCP server and the API up"
                .to_string(),
        };
    }
    if serving.is_empty() {
        return Outcome::Fail {
            observed: format!(
                "no ready nico-api endpoint in {namespace}: the Service has no pod to serve a request (read from {from})"
            ),
            fix: "deploy Core (`setup.sh` phase 6) and run this again with the DHCP server and the API up"
                .to_string(),
        };
    }
    if nodes.is_some_and(|n| n.len() == 1) {
        return Outcome::Skip(
            "the cluster has one node: there is no path between nodes to test".to_string(),
        );
    }
    let list = |pods: &[&Pod]| {
        pods.iter()
            .map(|p| format!("{}@{}", p.name, p.node))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let endpoint_nodes = serving.iter().cloned().collect::<Vec<_>>().join(", ");
    // A DHCP pod whose every ready endpoint is on its own node.
    let local_only: Vec<&Pod> = dhcp
        .iter()
        .copied()
        .filter(|d| serving.iter().all(|n| *n == d.node))
        .collect();
    let Some(first) = local_only.first() else {
        // Every DHCP pod has an endpoint on another node. Crossing is certain only when none has
        // one of its own: otherwise a request can be served locally.
        let always = dhcp.iter().all(|d| !serving.contains(&d.node));
        return Outcome::Pass(if always {
            format!(
                "every ready nico-api endpoint is on a node other than the DHCP pods', so the path from a DHCP pod to the API crosses nodes (nico-dhcp: {}, nico-api endpoints on: {endpoint_nodes}); read from {from}",
                list(&dhcp)
            )
        } else {
            format!(
                "the path from a DHCP pod to the API can cross nodes: ready nico-api endpoints are on {endpoint_nodes}, but one is on a DHCP pod's own node, so a request may be served locally and a single run may not exercise it (nico-dhcp: {}); read from {from}",
                list(&dhcp)
            )
        });
    };
    let node = &first.node;
    let api_here: Vec<&str> = api.iter().map(|p| p.name.as_str()).collect();
    let observed = format!(
        "cross-node not exercised: {} and every ready nico-api endpoint ({}) run on node {node}, so `fabric.dhcp.api-path` tested a path that never left the node and a fault in the pod network between nodes would stay hidden; read from {from}",
        first.name,
        if api_here.is_empty() {
            endpoint_nodes
        } else {
            api_here.join(", ")
        }
    );
    // The steps move the API pod off the node: only when another node can take it.
    let destination = nodes.is_none_or(|ns| ns.iter().any(|n| n.name != *node && n.schedulable));
    if !destination {
        return Outcome::Warn {
            observed,
            fix: format!(
                "no other node takes new pods, so the API pods cannot be moved off {node}: uncordon a node or add one, then run this again"
            ),
        };
    }
    let deployment = api_here.first().map_or("nico-api", |p| deployment(p));
    // A node that is already cordoned stays as it is: it is uncordoned only when these steps
    // cordoned it. Where the nodes could not be read, the person is told to check.
    let cordoned = nodes.is_some_and(|ns| ns.iter().any(|n| n.name == *node && !n.schedulable));
    let mut steps = Vec::new();
    if !cordoned {
        steps.push(format!("kubectl cordon {node}"));
    }
    steps.push(format!(
        "kubectl -n {namespace} rollout restart deployment/{deployment}"
    ));
    steps.push(format!(
        "kubectl -n {namespace} rollout status deployment/{deployment} --timeout=180s, and if it times out, kubectl -n {namespace} rollout undo deployment/{deployment}{}",
        if cordoned {
            String::new()
        } else {
            format!(" and kubectl uncordon {node}")
        }
    ));
    steps.push("run `fabric.dhcp.api-path` and this check again".to_string());
    if !cordoned {
        steps.push(format!("kubectl uncordon {node}"));
    }
    let steps = steps
        .iter()
        .enumerate()
        .map(|(i, step)| format!("{}. {step}", i + 1))
        .collect::<Vec<_>>()
        .join("; ");
    let unknown = if nodes.is_none() {
        format!(
            " If {node} is already cordoned (`kubectl get node {node} -o jsonpath='{{.spec.unschedulable}}'` prints true), leave it so: skip the cordon and the uncordon."
        )
    } else {
        String::new()
    };
    Outcome::Warn {
        observed,
        fix: format!(
            "to exercise a path between nodes, first confirm another node can run the API pod (`kubectl get nodes`: Ready and not cordoned, with room for the pod); the API restarts, and under the default rolling update the old pod keeps serving until the new one is ready: {steps}.{unknown}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// [`super::judge`] for a site in the default namespace.
    fn judge(
        pods: &[Pod],
        serving: &BTreeSet<String>,
        nodes: Option<&[Node]>,
        from: &str,
    ) -> Outcome {
        super::judge(pods, serving, nodes, from, &Namespace::default())
    }

    fn pod(name: &str, node: &str) -> Pod {
        Pod {
            name: name.to_string(),
            node: node.to_string(),
        }
    }

    fn set(nodes: &[&str]) -> BTreeSet<String> {
        nodes.iter().map(|n| n.to_string()).collect()
    }

    fn node(name: &str, schedulable: bool) -> Node {
        Node {
            name: name.to_string(),
            schedulable,
        }
    }

    /// The listing the script reads: only running pods with a node are pods; a finished migration
    /// job, a pending pod and a blank line are not.
    #[test]
    fn only_running_pods_with_a_node_are_read() {
        let text = "nico-dhcp-68b588d8dc-7gkt2   sc1    Running\n\
                    nico-api-b865776b4-zns7h     sc2    Running\n\
                    nico-api-migrate-7wlpk       sc1    Succeeded\n\
                    nico-pxe-5d7c9-abcde         <none> Pending\n\
                    \n\
                    nico-ntp-1-x                 sc3    Running\n";
        assert_eq!(
            parse_pods(text),
            [
                pod("nico-dhcp-68b588d8dc-7gkt2", "sc1"),
                pod("nico-api-b865776b4-zns7h", "sc2"),
                pod("nico-ntp-1-x", "sc3"),
            ]
        );
        assert!(
            is_dhcp(&pod("carbide-dhcp-6d4-xx", "n")) && is_dhcp(&pod("nico-dhcp-v6-1-x", "n"))
        );
        assert!(
            is_api(&pod("nico-api-b865776b4-zns7h", "n")) && is_api(&pod("carbide-api-1-x", "n"))
        );
        assert!(!is_api(&pod("nico-api-migrate-7wlpk", "n")));
        assert_eq!(deployment("nico-api-b865776b4-zns7h"), "nico-api");
    }

    /// The nodes say whether they take pods, and the endpoints name the nodes that serve.
    #[test]
    fn nodes_and_endpoints_are_read() {
        assert_eq!(
            parse_nodes("sc1 <none>\nsc2 true\nsc3\n\n"),
            [node("sc1", true), node("sc2", false), node("sc3", true)]
        );
        assert_eq!(
            parse_endpoints("sc1\n\nsc2\n<none>\nsc1\n"),
            set(&["sc1", "sc2"])
        );
        assert!(parse_endpoints("").is_empty());
    }

    /// The script asks for the ready endpoints of the Service, under either name.
    #[test]
    fn the_script_reads_the_ready_endpoints() {
        let s = script(&Namespace::default());
        assert!(s.contains("for svc in nico-api carbide-api; do out=$(kubectl -n nico-system get endpoints $svc -o jsonpath="), "{s}");
        // Only stdout is the node list: the warnings and errors of `kubectl` are kept apart.
        assert!(
            s.contains("2>/dev/null); st=$?; [ \"$st\" = 0 ] && break; done"),
            "{s}"
        );
        assert!(
            s.contains("get endpoints nico-api 2>&1 >/dev/null | head -n 1"),
            "{s}"
        );
        assert!(
            s.contains("{.nodeName}") && s.contains("@@nico-pre:endpoints@@"),
            "{s}"
        );
        assert!(s.contains("UNSCHEDULABLE:.spec.unschedulable"), "{s}");
    }

    /// Every ready endpoint on another node passes as crossing; some on the DHCP pod's own node
    /// passes as possible only; all on its node warns and prints the steps with the real names; a
    /// running pod that is not ready does not count; one node skips; no DHCP pod or no ready
    /// endpoint fails.
    #[test]
    fn judging_where_the_pods_run() {
        let dhcp = pod("nico-dhcp-aaa-1", "sc1");
        let api = |n: &str| pod(&format!("nico-api-bbb-{n}"), n);
        let three = [node("sc1", true), node("sc2", true), node("sc3", true)];

        let Outcome::Pass(text) = judge(
            &[dhcp.clone(), api("sc2")],
            &set(&["sc2"]),
            Some(&three),
            "sc1",
        ) else {
            panic!("not a pass")
        };
        assert_eq!(
            text,
            "every ready nico-api endpoint is on a node other than the DHCP pods', so the path from a DHCP pod to the API crosses nodes (nico-dhcp: nico-dhcp-aaa-1@sc1, nico-api endpoints on: sc2); read from sc1"
        );

        // One endpoint on the DHCP pod's node and one elsewhere: a request may be served locally,
        // so the path can cross nodes and a run may not show it.
        let Outcome::Pass(text) = judge(
            &[dhcp.clone(), api("sc1"), api("sc2")],
            &set(&["sc1", "sc2"]),
            Some(&three),
            "sc1",
        ) else {
            panic!("not a pass")
        };
        assert!(
            text.starts_with("the path from a DHCP pod to the API can cross nodes:"),
            "{text}"
        );
        assert!(text.contains("may be served locally"), "{text}");

        let Outcome::Warn { observed, fix } = judge(
            &[dhcp.clone(), api("sc1")],
            &set(&["sc1"]),
            Some(&three),
            "sc1",
        ) else {
            panic!("not a warning")
        };
        assert!(
            observed.starts_with(
                "cross-node not exercised: nico-dhcp-aaa-1 and every ready nico-api endpoint (nico-api-bbb-sc1) run on node sc1,"
            ),
            "{observed}"
        );
        // The pod is replaced by a rolling restart, not deleted, and the steps can be backed out.
        assert!(fix.contains("1. kubectl cordon sc1; 2. kubectl -n nico-system rollout restart deployment/nico-api;"), "{fix}");
        assert!(fix.contains("--timeout=180s, and if it times out, kubectl -n nico-system rollout undo deployment/nico-api and kubectl uncordon sc1"), "{fix}");
        assert!(
            fix.contains("5. kubectl uncordon sc1") && !fix.contains("delete pod"),
            "{fix}"
        );

        // A pod on another node that is running but not a ready endpoint serves nothing.
        assert!(matches!(
            judge(
                &[dhcp.clone(), api("sc1"), api("sc2")],
                &set(&["sc1"]),
                Some(&three),
                "sc1"
            ),
            Outcome::Warn { .. }
        ));

        // The steps move the API pod: without another node that takes it they are not printed.
        let cordoned = [node("sc1", true), node("sc2", false)];
        let Outcome::Warn { fix, .. } = judge(
            &[dhcp.clone(), api("sc1")],
            &set(&["sc1"]),
            Some(&cordoned),
            "sc1",
        ) else {
            panic!("not a warning")
        };
        assert!(fix.starts_with("no other node takes new pods"), "{fix}");
        // A node that was already cordoned is left cordoned: no cordon, no uncordon.
        let already = [node("sc1", false), node("sc2", true)];
        let Outcome::Warn { fix, .. } = judge(
            &[dhcp.clone(), api("sc1")],
            &set(&["sc1"]),
            Some(&already),
            "sc1",
        ) else {
            panic!("not a warning")
        };
        assert!(
            fix.contains("rollout restart")
                && !fix.contains("kubectl cordon")
                && !fix.contains("kubectl uncordon"),
            "{fix}"
        );
        assert!(
            fix.contains("1. kubectl -n nico-system rollout restart deployment/nico-api; 2. "),
            "{fix}"
        );
        // A node list that could not be read does not stop the judgement or the steps.
        let Outcome::Warn { fix, .. } =
            judge(&[dhcp.clone(), api("sc1")], &set(&["sc1"]), None, "sc1")
        else {
            panic!("not a warning")
        };
        assert!(fix.contains("rollout restart"), "{fix}");

        assert!(matches!(
            judge(&[dhcp.clone(), api("sc1")], &set(&["sc1"]), Some(&[node("sc1", true)]), "sc1"),
            Outcome::Skip(w) if w.starts_with("the cluster has one node")
        ));

        let Outcome::Fail { observed, .. } =
            judge(&[api("sc2")], &set(&["sc2"]), Some(&three), "sc1")
        else {
            panic!("not a failure")
        };
        assert!(
            observed.starts_with("no running nico-dhcp pod"),
            "{observed}"
        );
        let Outcome::Fail { observed, .. } = judge(&[dhcp], &set(&[]), Some(&three), "sc1") else {
            panic!("not a failure")
        };
        assert!(
            observed.starts_with("no ready nico-api endpoint"),
            "{observed}"
        );
    }

    /// The stand-in `ssh` for the whole check: it prints the pod, endpoint and node listings.
    fn stand_in(dir: &std::path::Path, pods: &str, endpoints: &str, nodes: &str) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "cat <<'NICO_EOF'\n@@nico-pre:pods@@\n{pods}\nstatus=0\n@@nico-pre:endpoints@@\n{endpoints}\n@@nico-pre:nodes@@\n{nodes}\nstatus=0\nNICO_EOF\nprintf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example: DHCP and API endpoints on different nodes pass; on one
    /// node it warns; endpoints that cannot be read are an error, since placement cannot be
    /// established; a controller that cannot run `kubectl` is an error.
    #[test]
    fn the_check_reads_the_pods_of_a_controller() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let run = |pods: &str, endpoints: &str, nodes: &str| {
                check(ctx.sd, &stand_in(dir.path(), pods, endpoints, nodes))
            };
            let different = "nico-dhcp-68b588d8dc-7gkt2 sc1 Running\n\
                             nico-api-b865776b4-zns7h sc2 Running\n\
                             nico-api-migrate-7wlpk sc1 Succeeded";
            let ok = "sc1 <none>\nsc2 <none>\nsc3 <none>";
            assert!(matches!(
                run(different, "sc2\nstatus=0", ok).unwrap(),
                Outcome::Pass(_)
            ));
            let same = different.replace("zns7h sc2", "zns7h sc1");
            let Outcome::Warn { observed, .. } = run(&same, "sc1\nstatus=0", ok).unwrap() else {
                panic!("not a warning")
            };
            assert!(observed.contains("run on node sc1"), "{observed}");

            let err = run(
                different,
                "Error from server (Forbidden): endpoints is forbidden\nstatus=1",
                ok,
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("placement could not be established"), "{err}");

            let failing = Runner::default().with_ssh_program("false");
            assert!(check(ctx.sd, &failing).is_err());
        });
    }

    /// A site definition that names another namespace: every `kubectl -n` the check runs and
    /// every one in its fix uses it, and a missing pod is reported in it.
    #[test]
    fn another_namespace_is_read_and_printed() {
        let example = Example::new();
        crate::fixture::with_namespace(&example, "tenant-nico");
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let one_node = "@@nico-pre:pods@@\n\
                            nico-dhcp-aaa-1 sc1 Running\n\
                            nico-api-bbb-1 sc1 Running\n\
                            status=0\n\
                            @@nico-pre:endpoints@@\nsc1\nstatus=0\n\
                            @@nico-pre:nodes@@\nsc1 <none>\nsc2 <none>\nstatus=0";
            let (runner, commands) = crate::fixture::recording_ssh(dir.path(), one_node);
            let Outcome::Warn { fix, .. } = check(ctx.sd, &runner).unwrap() else {
                panic!("not a warning")
            };
            let scripts = std::fs::read_to_string(commands).unwrap();
            for text in [scripts.as_str(), fix.as_str()] {
                let namespaces = crate::fixture::kubectl_namespaces(text);
                assert!(
                    !namespaces.is_empty() && namespaces.iter().all(|n| *n == "tenant-nico"),
                    "{namespaces:?}: {text}"
                );
            }

            let dir = tempfile::tempdir().unwrap();
            let no_pods = "@@nico-pre:pods@@\nstatus=0\n@@nico-pre:endpoints@@\nsc1\nstatus=0";
            let (runner, _) = crate::fixture::recording_ssh(dir.path(), no_pods);
            let Outcome::Fail { observed, .. } = check(ctx.sd, &runner).unwrap() else {
                panic!("not a failure")
            };
            assert!(
                observed.starts_with("no running nico-dhcp pod in tenant-nico "),
                "{observed}"
            );
        });
    }
}
