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

//! `fabric.bgp.leaf-password`: where the datacenter enforces a BGP password on the DPU-facing
//! ToR ports, the leaf sessions of each control-plane DPU are Established with a password in
//! force.
//!
//! The site yaml of the control-plane DPUs says whether the DPUs were built with the password
//! (`installWithLeafPassword`); the password itself is never in a file, so the check does not
//! know it and does not ask for it. FRR's `show bgp neighbors json` says whether a session has a
//! password in force (`authenticationEnabled`) without printing it. A session that is up with
//! one holds the password the leaf enforces; one that is not up with one is a password the leaf
//! does not share, or a leaf that does not answer.

use eyre::eyre;

use super::frr::{self, Neighbor};
use crate::collaterals;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner};
use crate::sitedef::SiteDef;

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    let configured = collaterals::cp_dpu_site_yaml_if_dpu(ctx)?.is_some_and(|f| {
        f.site
            .install_with_leaf_password
            .as_ref()
            .and_then(serde_yaml::Value::as_bool)
            == Some(true)
    });
    check(ctx.sd, control_plane_dpu, configured, &probe::shared())
}

/// What is wrong with the leaf sessions of one DPU, or what held.
fn judge(neighbors: &[Neighbor], uplinks: &[String]) -> Result<String, Vec<String>> {
    let mut problems = Vec::new();
    for name in uplinks {
        let Some(n) = neighbors.iter().find(|n| &n.name == name) else {
            problems.push(format!("{name}: FRR has no such neighbour"));
            continue;
        };
        let established = n.state == "Established";
        match (established, n.authenticated) {
            (true, true) => {}
            (true, false) => problems.push(format!(
                "{name}: Established with no password in force, though one is configured"
            )),
            (false, true) => problems.push(format!(
                "{name}: {} with the password set: it differs from the leaf's, or the leaf does not answer",
                n.state
            )),
            (false, false) => problems.push(format!(
                "{name}: {} with no password in force on the DPU",
                n.state
            )),
        }
    }
    if problems.is_empty() {
        Ok(format!(
            "{} Established with the password in force",
            uplinks.join(", ")
        ))
    } else {
        Err(problems)
    }
}

/// Adds the fix of each of `problems` to `fixes`, each fix once.
fn add_fixes(problems: &[String], fixes: &mut Vec<&'static str>) {
    for problem in problems {
        let fix = fix_for(problem);
        if !fixes.contains(&fix) {
            fixes.push(fix);
        }
    }
}

/// What to fix: a neighbour FRR does not have is not a password problem.
fn fix_for(problems: &str) -> &'static str {
    if problems.contains("FRR has no such neighbour") {
        "verify the HBN neighbour configuration and the stated uplink (`uplinks` of the site \
         controller): a neighbour FRR does not have is not fixed by the password"
    } else {
        "make the password the leaf enforces the one the DPUs were built with \
         (`installWithLeafPassword`: asked for by `build-dpu-install-iso.sh` or read \
         from `BGP_LEAF_SESSION_PASSWORD`)"
    }
}

fn check(
    sd: &SiteDef,
    control_plane_dpu: bool,
    configured: bool,
    runner: &Runner,
) -> eyre::Result<Outcome> {
    if !control_plane_dpu {
        return Ok(Outcome::Skip(
            "no DPU: the leaf password is set on the control-plane DPUs' sessions".to_string(),
        ));
    }
    if !configured {
        return Ok(Outcome::Skip(
            "no leaf password is configured (installWithLeafPassword is not true in the control-plane DPU site yaml)"
                .to_string(),
        ));
    }
    let dpus = frr::dpus(sd);
    if dpus.read.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no site controller states dpuSsh{}",
            frr::deferred_note(&dpus.deferred)
        )));
    }
    let (mut fails, mut unreached, mut held) = (Vec::new(), Vec::new(), Vec::new());
    // The fix of each problem, not of each machine's problems together: a DPU with a missing
    // neighbour and a session without the password needs both, and each fix is said once.
    let mut fixes: Vec<&str> = Vec::new();
    for dpu in &dpus.read {
        let sc = dpu.controller;
        let neighbors = frr::read_hbn(
            runner,
            &dpu.target,
            &[("neighbors", "vtysh -c 'show bgp neighbors json'")],
        )
        .and_then(|s| frr::parse_neighbors(s.get("neighbors").unwrap_or_default()));
        match neighbors {
            Err(e) => unreached.push(format!("the DPU of {}: {e}", sc.host_name)),
            Ok(neighbors) => match judge(&neighbors, &frr::uplink_peers(sc)) {
                Ok(text) => held.push(format!("{}: {text}", sc.host_name)),
                Err(problems) => {
                    add_fixes(&problems, &mut fixes);
                    fails.push(format!("{}: {}", sc.host_name, problems.join("; ")));
                }
            },
        }
    }
    let note = frr::deferred_note(&dpus.deferred);
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{}{note}", fails.join("; ")),
            fix: fixes.join("; "),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!(
            "could not read the BGP neighbours of {}",
            unreached.join("; ")
        ));
    }
    Ok(Outcome::Pass(format!("{}{note}", held.join("; "))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::frr::{neighbors_with_names, real};
    use crate::fixture::Example;

    fn neighbors(heading: &str) -> Vec<Neighbor> {
        frr::parse_neighbors(&neighbors_with_names(&real(heading), &["p0_if", "p1_if"])).unwrap()
    }

    fn uplinks() -> Vec<String> {
        vec!["p0_if".to_string(), "p1_if".to_string()]
    }

    /// Real FRR output: a session up with the password in force passes; each way it can fail is
    /// named: a password that differs, none on the DPU while the leaf wants one, a session up
    /// without one though one is configured, and a leaf that is gone.
    #[test]
    fn the_leaf_sessions_are_judged_by_state_and_password() {
        assert_eq!(
            judge(
                &neighbors("neighbors: Established, password in force"),
                &uplinks()
            ),
            Ok("p0_if, p1_if Established with the password in force".to_string())
        );
        let cases = [
            (
                "neighbors: a password that differs",
                "p0_if: Connect with the password set: it differs from the leaf's, or the leaf does not answer",
            ),
            (
                "neighbors: no password on this side",
                "p0_if: Connect with no password in force on the DPU",
            ),
            (
                "neighbors: Established with no password",
                "p0_if: Established with no password in force, though one is configured",
            ),
            (
                "neighbors: the leaf gone",
                "p0_if: Active with no password in force on the DPU",
            ),
        ];
        for (heading, want) in cases {
            let problems = judge(&neighbors(heading), &uplinks()).unwrap_err();
            assert_eq!(problems.len(), 2, "{heading}: {problems:?}");
            assert_eq!(problems[0], want, "{heading}");
        }
        // An uplink FRR has no neighbour for is named.
        let only_p0 = vec![neighbors("neighbors: Established, password in force").remove(0)];
        assert_eq!(
            judge(&only_p0, &uplinks()).unwrap_err(),
            ["p1_if: FRR has no such neighbour"]
        );
    }

    fn site(dir: &std::path::Path, neighbors: &str) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "echo '@@nico-pre:neighbors@@'\ncat <<'NICO_EOF'\n{neighbors}\nNICO_EOF\nprintf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example: it skips while the site yaml does not ask for a
    /// leaf password, passes when every DPU holds it, fails naming the controllers whose
    /// sessions do not, and is an error for a DPU it cannot read.
    #[test]
    fn the_check_follows_the_site_yaml_and_reads_every_dpu() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let outcome = example.run(run);
            assert!(
                matches!(&outcome, Outcome::Skip(w) if w.contains("no leaf password is configured")),
                "{outcome:?}"
            );
            assert!(matches!(
                check(ctx.sd, false, true, &Runner::default()).unwrap(),
                Outcome::Skip(w) if w.contains("no DPU")
            ));
        });
        example.splice(
            "control-plane-dpu/site.yaml",
            "ubuntuPasswordHash",
            "installWithLeafPassword: true\nubuntuPasswordHash",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let up = neighbors_with_names(
                &real("neighbors: Established, password in force"),
                &["p0_if", "p1_if"],
            );
            let outcome = probe::with_test_runner(site(dir.path(), &up), || run(ctx).unwrap());
            assert_eq!(
                outcome,
                Outcome::Pass(
                    "sc1: p0_if, p1_if Established with the password in force; \
                     sc2: p0_if, p1_if Established with the password in force; \
                     sc3: p0_if, p1_if Established with the password in force"
                        .to_string()
                )
            );

            let wrong = neighbors_with_names(
                &real("neighbors: a password that differs"),
                &["p0_if", "p1_if"],
            );
            let outcome = check(ctx.sd, true, true, &site(dir.path(), &wrong)).unwrap();
            let Outcome::Fail { observed, fix } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.starts_with("sc1: p0_if: Connect with the password set")
                    && observed.contains("; sc3: p0_if: Connect"),
                "{observed}"
            );
            assert!(fix.contains("installWithLeafPassword"), "{fix}");

            let broken = dir.path().join("broken");
            std::fs::create_dir(&broken).unwrap();
            let err = check(
                ctx.sd,
                true,
                true,
                &site(&broken, "% No BGP neighbors found"),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("the DPU of sc1: % No BGP neighbors found"),
                "{err}"
            );
        });
    }

    /// Each problem has its own fix: a missing neighbour gets the HBN advice alone, a session
    /// without the password gets the password advice, and a DPU with both gets both, each once.
    #[test]
    fn each_problem_has_its_own_fix() {
        let missing = "p0_if: FRR has no such neighbour".to_string();
        let no_password =
            "p1_if: Established with no password in force, though one is configured".to_string();
        let mut fixes = Vec::new();
        add_fixes(std::slice::from_ref(&missing), &mut fixes);
        assert_eq!(fixes.len(), 1);
        assert!(
            fixes[0].contains("HBN neighbour configuration"),
            "{fixes:?}"
        );

        let mut fixes = Vec::new();
        add_fixes(&[missing, no_password.clone()], &mut fixes);
        assert_eq!(fixes.len(), 2, "{fixes:?}");
        assert!(fixes[0].contains("HBN neighbour configuration"));
        assert!(fixes[1].contains("installWithLeafPassword"));

        // The same fix from another DPU is not said twice.
        add_fixes(&[no_password], &mut fixes);
        assert_eq!(fixes.len(), 2);
    }
}
