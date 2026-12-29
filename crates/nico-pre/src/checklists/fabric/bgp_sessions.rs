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

//! `fabric.bgp.sessions`: the BGP sessions of each control-plane DPU to the ToRs are Established,
//! with the ASNs the site definition lays out.
//!
//! Read from FRR inside the `doca-hbn` container with `show bgp summary json` over `dpuSsh`. The
//! DPU peers with each ToR over an unnumbered session on `p0_if` and `p1_if`, which FRR names by
//! the interface; the ToR's ASN is `datacenterAsn` and the DPU's is the one of its `nodeId`.

use std::collections::BTreeSet;

use eyre::eyre;

use super::frr::{self, Summary};
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner};
use crate::sitedef::SiteDef;

/// The address families of the uplink sessions that are judged, as FRR names them.
const FAMILIES: [(&str, &str); 2] = [("ipv4Unicast", "IPv4"), ("ipv6Unicast", "IPv6")];

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check(ctx.sd, control_plane_dpu, &probe::shared())
}

/// What is wrong with the sessions of one DPU, or what held: each uplink's peer must exist for
/// IPv4, be Established in every family it is configured for, and, once established, carry the
/// ASNs the layout states (a session that never came up reports no remote ASN to compare).
fn judge(
    summary: &Summary,
    uplinks: &[String],
    local: u32,
    remote: u32,
) -> Result<String, Vec<String>> {
    let mut problems = Vec::new();
    let mut families = BTreeSet::new();
    for name in uplinks {
        let found: Vec<_> = FAMILIES
            .iter()
            .filter_map(|(key, label)| {
                summary
                    .afi(key)
                    .iter()
                    .find(|p| &p.name == name)
                    .map(|p| (*label, p))
            })
            .collect();
        if !found.iter().any(|(label, _)| *label == "IPv4") {
            problems.push(format!("{name}: no IPv4 BGP session is configured"));
            continue;
        }
        if let Some((_, p)) = found.iter().find(|(_, p)| !p.established()) {
            problems.push(format!(
                "{name}: the session is {}, not Established",
                p.state
            ));
            continue;
        }
        let (_, p) = found[0];
        if p.remote_as != Some(remote) {
            problems.push(format!(
                "{name}: the ToR's ASN is {}, the site definition says {remote} (datacenterAsn)",
                p.remote_as.map_or("unknown".to_string(), |a| a.to_string())
            ));
        }
        if p.local_as != Some(local) {
            problems.push(format!(
                "{name}: the DPU's ASN is {}, the site definition says {local} (bgpAsnStart plus its nodeId, or asnLayout)",
                p.local_as.map_or("unknown".to_string(), |a| a.to_string())
            ));
        }
        families.extend(found.iter().map(|(label, _)| *label));
    }
    if problems.is_empty() {
        Ok(format!(
            "{} Established ({}), local {local}, remote {remote}",
            uplinks.join(", "),
            families.into_iter().collect::<Vec<_>>().join(", ")
        ))
    } else {
        Err(problems)
    }
}

fn check(sd: &SiteDef, control_plane_dpu: bool, runner: &Runner) -> eyre::Result<Outcome> {
    if !control_plane_dpu {
        return Ok(Outcome::Skip(
            "no DPU: the site controllers run no FRR of their own, MetalLB peers with the ToRs (see platform.metallb.ready)"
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
    let remote = sd.network.datacenter_asn;
    let (mut fails, mut unreached, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for dpu in &dpus.read {
        let sc = dpu.controller;
        let local = sd.network.site_controller_asn(sc.node_id);
        let summary = frr::read_hbn(
            runner,
            &dpu.target,
            &[("summary", "vtysh -c 'show bgp summary json'")],
        )
        .and_then(|s| frr::parse_summary(s.get("summary").unwrap_or_default()));
        match summary {
            Err(e) => unreached.push(format!("the DPU of {}: {e}", sc.host_name)),
            Ok(summary) => match judge(&summary, &frr::uplink_peers(sc), local, remote) {
                Ok(held_text) => held.push(format!("{}: {held_text}", sc.host_name)),
                Err(problems) => fails.push(format!("{}: {}", sc.host_name, problems.join("; "))),
            },
        }
    }
    let note = frr::deferred_note(&dpus.deferred);
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{}{note}", fails.join("; ")),
            fix: "the ToR's BGP configuration toward the DPU's ports (neighbour, remote ASN, \
                  address families), or the ASN layout in the site definition (`datacenterAsn`, \
                  `bgpAsnStart`, `asnLayout`)"
                .to_string(),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!(
            "could not read the BGP sessions of {}",
            unreached.join("; ")
        ));
    }
    Ok(Outcome::Pass(format!("{}{note}", held.join("; "))))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::checklists::fabric::frr::{real, summary_with_peers};
    use crate::fixture::Example;

    fn names() -> Vec<String> {
        vec!["p0_if".to_string(), "p1_if".to_string()]
    }

    fn summary(heading: &str) -> Summary {
        frr::parse_summary(&summary_with_peers(&real(heading), &["p0_if", "p1_if"])).unwrap()
    }

    fn one(name: &str, state: &str) -> serde_json::Value {
        json!({ name: { "remoteAs": 65034, "localAs": 1, "state": state } })
    }

    /// Real FRR output judged: both sessions Established with the stated ASNs pass; a session
    /// stuck in `Connect` or `Active` fails naming the state; a different ASN on either side
    /// fails naming both; a missing peer fails.
    #[test]
    fn the_sessions_of_a_dpu_are_judged_by_state_and_asn() {
        let up = summary("summary: unnumbered");
        assert_eq!(
            judge(&up, &names(), 4244766861, 65034),
            Ok("p0_if, p1_if Established (IPv4), local 4244766861, remote 65034".to_string())
        );
        let p2 = vec!["p0_if".to_string(), "p2_if".to_string()];
        let cases = [
            (
                "a wrong remote ASN",
                judge(&up, &names(), 4244766861, 65035),
                "the ToR's ASN is 65034, the site definition says 65035",
            ),
            (
                "a wrong local ASN",
                judge(&up, &names(), 4244766862, 65034),
                "the DPU's ASN is 4244766861, the site definition says 4244766862",
            ),
            (
                "a password that differs",
                judge(
                    &summary("summary: a password that differs"),
                    &names(),
                    4244766861,
                    65034,
                ),
                "p0_if: the session is Connect, not Established",
            ),
            (
                "the leaf gone",
                judge(
                    &summary("summary: the leaf gone"),
                    &names(),
                    4244766861,
                    65034,
                ),
                "p1_if: the session is Active, not Established",
            ),
            (
                "an uplink with no peer",
                judge(&up, &p2, 4244766861, 65034),
                "p2_if: no IPv4 BGP session is configured",
            ),
        ];
        for (name, got, want) in cases {
            let problems = got.unwrap_err().join("; ");
            assert!(problems.contains(want), "{name}: {problems}");
        }
    }

    /// A session that never came up reports no ASN to compare, so only its state is said; and
    /// IPv6 is judged where it is configured: an Established pair is named, and a down IPv6
    /// session fails though IPv4 is up.
    #[test]
    fn never_established_sessions_and_ipv6_are_judged_as_stated() {
        let p0 = vec!["p0_if".to_string()];
        let never = json!({ "ipv4Unicast": { "peers": {
            "p0_if": { "remoteAs": 0, "localAs": 4244766861u32, "state": "Idle" } } } });
        assert_eq!(
            judge(
                &frr::parse_summary(&never.to_string()).unwrap(),
                &p0,
                4244766861,
                65034
            )
            .unwrap_err(),
            ["p0_if: the session is Idle, not Established"]
        );
        let both = |v6: &str| {
            let s = json!({
                "ipv4Unicast": { "peers": one("p0_if", "Established") },
                "ipv6Unicast": { "peers": one("p0_if", v6) },
            });
            frr::parse_summary(&s.to_string()).unwrap()
        };
        assert_eq!(
            judge(&both("Established"), &p0, 1, 65034),
            Ok("p0_if Established (IPv4, IPv6), local 1, remote 65034".to_string())
        );
        assert_eq!(
            judge(&both("Active"), &p0, 1, 65034).unwrap_err(),
            ["p0_if: the session is Active, not Established"]
        );
    }

    /// A stand-in `ssh` for the example's DPUs: each answers `show bgp summary json` with the
    /// capture, its local ASN set to the one the site definition gives its controller when
    /// `own_asn` (`bgpAsnStart` plus the node id), and with the first controller's otherwise.
    fn site(dir: &std::path::Path, summary: &str, own_asn: bool) -> Runner {
        let mut cases = String::new();
        for (n, ip) in [(1, 55), (2, 56), (3, 57)] {
            let asn = if own_asn {
                4244766860u32 + n
            } else {
                4244766861
            };
            let body = summary.replace("4244766861", &asn.to_string());
            cases.push_str(&format!(
                "  *10.10.248.{ip}*) echo '@@nico-pre:summary@@'; cat <<'NICO_EOF'\n{body}\nNICO_EOF\n;;\n"
            ));
        }
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!("case \"$*\" in\n{cases}esac\nprintf '\\n@nico-pre-exit=0@\\n' >&2"),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example's three controllers: each DPU's own ASN passes all
    /// three; one capture served to all fails the other two naming their ASN; and a DPU that
    /// cannot be read is an error.
    #[test]
    fn the_check_reads_every_dpu_and_names_the_ones_that_differ() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let up = summary_with_peers(&real("summary: unnumbered"), &["p0_if", "p1_if"]);
            let outcome = check(ctx.sd, true, &site(dir.path(), &up, true)).unwrap();
            assert_eq!(
                outcome,
                Outcome::Pass(
                    "sc1: p0_if, p1_if Established (IPv4), local 4244766861, remote 65034; \
                     sc2: p0_if, p1_if Established (IPv4), local 4244766862, remote 65034; \
                     sc3: p0_if, p1_if Established (IPv4), local 4244766863, remote 65034"
                        .to_string()
                )
            );

            let outcome = check(ctx.sd, true, &site(dir.path(), &up, false)).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains(
                    "sc2: p0_if: the DPU's ASN is 4244766861, the site definition says 4244766862"
                ) && observed.contains(
                    "sc3: p0_if: the DPU's ASN is 4244766861, the site definition says 4244766863"
                ),
                "{observed}"
            );
            assert!(!observed.contains("sc1:"), "{observed}");

            let outcome =
                probe::with_test_runner(site(dir.path(), &up, true), || run(ctx).unwrap());
            assert!(matches!(outcome, Outcome::Pass(_)), "{outcome:?}");

            let broken = dir.path().join("broken");
            std::fs::create_dir(&broken).unwrap();
            let err = check(
                ctx.sd,
                true,
                &site(&broken, "vtysh: command not found", true),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("the DPU of sc1: vtysh: command not found"),
                "{err}"
            );
        });
    }

    /// With no DPU the check skips; a controller without `dpuSsh` is deferred in the result of
    /// the others; and with none at all it skips naming them.
    #[test]
    fn no_dpu_or_no_dpu_access_is_a_skip_or_a_deferral() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            assert!(matches!(
                check(ctx.sd, false, &Runner::default()).unwrap(),
                Outcome::Skip(w) if w.contains("no DPU")
            ));
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "dpuSsh: { address: 10.10.248.55, user: ubuntu },",
            "",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let up = summary_with_peers(&real("summary: unnumbered"), &["p0_if", "p1_if"]);
            let outcome = check(ctx.sd, true, &site(dir.path(), &up, true)).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with("sc2:")
                    && text.ends_with("; deferred: the DPU of sc1 (no dpuSsh)"),
                "{text}"
            );
        });
        let example = Example::new();
        for ip in [55, 56, 57] {
            example.splice(
                "site-def.yaml",
                &format!("dpuSsh: {{ address: 10.10.248.{ip}, user: ubuntu }},"),
                "",
            );
        }
        example.with_ctx(|ctx| {
            let outcome = check(ctx.sd, true, &Runner::default()).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(w) if w.contains("no site controller states dpuSsh") && w.contains("the DPU of sc1 (no dpuSsh)")),
                "{outcome:?}"
            );
        });
    }
}
