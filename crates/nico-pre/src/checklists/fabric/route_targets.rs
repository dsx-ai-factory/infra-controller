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

//! `fabric.evpn.route-targets`: with the SMN on the control-plane DPU, the DPU's control-plane VRF
//! imports and exports the route targets the site definition states, and EVPN routes carrying
//! the datacenter's route targets arrive.
//!
//! The startup configuration of such a DPU (`startupSMN.template`) puts the control plane in the
//! VRF `vpc_<controlPlaneVni>` and gives it three imports, `<datacenterAsn>:<n>` for the
//! managed-node BMC, admin network and site controller route targets, and one export, the site
//! controller route target under `siteControllerRoutesAsn`. FRR's running configuration shows
//! what is in force; `show bgp l2vpn evpn route json` shows the routes the DPU holds, each with its
//! route targets. The DPU originates the site controller route target itself, so a route carrying
//! it proves nothing about the fabric: routes are required for the other two.

use std::collections::BTreeSet;

use eyre::eyre;
use serde_json::Value;

use super::frr;
use crate::collaterals;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner};
use crate::sitedef::SiteDef;

/// What the site definition states the VRF carries.
struct Expected {
    vrf: String,
    /// `(route target, what it is for)`.
    imports: Vec<(String, &'static str)>,
    export: (String, &'static str),
}

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let on_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU")
        && frr::decided(ctx, "smn", "SMN on the control-plane DPU")?;
    // The ASN of the export is the site yaml's `siteControllerRoutesAsn`, which the site
    // definition does not carry; absent, the template's default is the datacenter's.
    // Read only when the SMN is on the DPU: with it elsewhere the check skips, and a missing site
    // yaml must not turn that skip into an error.
    let routes_asn = if on_dpu {
        collaterals::cp_dpu_site_yaml_if_dpu(ctx)?
            .and_then(|f| f.site.site_controller_routes_asn)
            .unwrap_or(ctx.sd.network.datacenter_asn)
    } else {
        ctx.sd.network.datacenter_asn
    };
    check(ctx.sd, on_dpu, routes_asn, &probe::shared())
}

fn expected(sd: &SiteDef, routes_asn: u32) -> eyre::Result<Option<Expected>> {
    let Some(fnn) = &sd.network.fnn else {
        return Ok(None);
    };
    let target = |key: &str| {
        fnn.route_targets
            .get(key)
            .copied()
            .ok_or_else(|| eyre!("network.fnn.routeTargets has no {key}"))
    };
    let dc = sd.network.datacenter_asn;
    Ok(Some(Expected {
        vrf: format!("vpc_{}", fnn.control_plane_vni),
        imports: vec![
            (
                format!("{dc}:{}", target("managedNodeBmc")?),
                "managedNodeBmc",
            ),
            (format!("{dc}:{}", target("adminNetwork")?), "adminNetwork"),
            (
                format!("{dc}:{}", target("siteController")?),
                "siteController",
            ),
        ],
        export: (
            format!("{routes_asn}:{}", target("siteController")?),
            "siteController",
        ),
    }))
}

/// The route targets FRR's running configuration gives the BGP instance of `vrf`: its
/// `route-target import` and `route-target export` lines; `None` when it has no such instance.
fn configured(config: &str, vrf: &str) -> Option<(BTreeSet<String>, BTreeSet<String>)> {
    let header = format!(" vrf {vrf}");
    let mut lines = config
        .lines()
        .skip_while(|l| !(l.starts_with("router bgp ") && l.ends_with(&header)));
    lines.next()?;
    let (mut imports, mut exports) = (BTreeSet::new(), BTreeSet::new());
    // The instance ends at the unindented `exit`.
    for line in lines.take_while(|l| l.trim_end() != "exit") {
        let line = line.trim();
        if let Some(rt) = line.strip_prefix("route-target import ") {
            imports.insert(rt.trim().to_string());
        } else if let Some(rt) = line.strip_prefix("route-target export ") {
            exports.insert(rt.trim().to_string());
        }
    }
    Some((imports, exports))
}

/// Whether a path of `show bgp l2vpn evpn route json` was originated by this DPU: FRR names the
/// peer of a local path `0.0.0.0` (or `::`), under `peer` or as `peerId`, and a received path by
/// the address of the neighbour. A DPU that exports a route target originates routes that carry
/// it, and those say nothing about what the ToRs send.
fn is_local_path(path: &serde_json::Map<String, Value>) -> bool {
    let id = path
        .get("peerId")
        .or_else(|| path.get("peer").and_then(|p| p.get("peerId")))
        .and_then(Value::as_str);
    matches!(id, Some("0.0.0.0" | "::" | "(unspec)" | "(null)" | ""))
}

/// Every route target (`<asn>:<n>`) an EVPN route in `show bgp l2vpn evpn route json` carries on
/// a path learned from a peer, found wherever the JSON puts its extended communities
/// (`RT:<asn>:<n>`).
fn received(text: &str) -> Result<BTreeSet<String>, String> {
    fn walk(v: &Value, out: &mut BTreeSet<String>) {
        match v {
            Value::String(s) => out.extend(
                s.split_whitespace()
                    .filter_map(|w| w.strip_prefix("RT:"))
                    .map(str::to_string),
            ),
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            Value::Object(o) if is_local_path(o) => {}
            Value::Object(o) => o.values().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let value: Value = serde_json::from_str(text.trim()).map_err(|_| {
        text.lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no output")
            .to_string()
    })?;
    let mut out = BTreeSet::new();
    walk(&value, &mut out);
    Ok(out)
}

/// What is wrong with one DPU's route targets, or what held.
fn judge(want: &Expected, config: &str, routes: &BTreeSet<String>) -> Result<String, Vec<String>> {
    let Some((imports, exports)) = configured(config, &want.vrf) else {
        return Err(vec![format!(
            "FRR has no BGP instance for the VRF {}",
            want.vrf
        )]);
    };
    let mut problems = Vec::new();
    for (rt, what) in &want.imports {
        if !imports.contains(rt) {
            problems.push(format!("{} does not import {rt} ({what})", want.vrf));
        }
    }
    if !exports.contains(&want.export.0) {
        problems.push(format!(
            "{} does not export {} ({})",
            want.vrf, want.export.0, want.export.1
        ));
    }
    // The DPU exports the site controller target itself: routes are required for the others.
    for (rt, what) in want.imports.iter().filter(|(_, w)| *w != "siteController") {
        if !routes.contains(rt) {
            problems.push(format!(
                "no EVPN route carries {rt} ({what}) toward the DPU"
            ));
        }
    }
    if problems.is_empty() {
        Ok(format!(
            "{} imports {}, exports {}; routes received for {}",
            want.vrf,
            want.imports
                .iter()
                .map(|(rt, _)| rt.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            want.export.0,
            want.imports
                .iter()
                .filter(|(_, w)| *w != "siteController")
                .map(|(rt, _)| rt.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
    } else {
        Err(problems)
    }
}

fn check(sd: &SiteDef, on_dpu: bool, routes_asn: u32, runner: &Runner) -> eyre::Result<Outcome> {
    if !on_dpu {
        return Ok(Outcome::Skip(
            "the SMN is not on the control-plane DPU: the ToR or the datacenter holds the route targets"
                .to_string(),
        ));
    }
    let Some(want) = expected(sd, routes_asn)? else {
        return Ok(Outcome::Skip(
            "network.fnn is not stated, so no route targets are expected".to_string(),
        ));
    };
    let dpus = frr::dpus(sd);
    if dpus.read.is_empty() {
        return Ok(Outcome::Skip(format!(
            "no site controller states dpuSsh{}",
            frr::deferred_note(&dpus.deferred)
        )));
    }
    // The EVPN table of a large site is megabytes of JSON: this read keeps more than the default
    // limit, and a table beyond even that is reported as an incomplete read.
    let runner = &runner.clone().with_max_output(frr::LARGE_TABLE_LIMIT);
    let (mut fails, mut unreached, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for dpu in &dpus.read {
        let sc = dpu.controller;
        let read = frr::read_hbn(
            runner,
            &dpu.target,
            &[
                ("config", "vtysh -c 'show running-config'"),
                ("routes", "vtysh -c 'show bgp l2vpn evpn route json'"),
            ],
        )
        .and_then(|s| {
            let config = s.get("config").unwrap_or_default().to_string();
            if !config.contains("router bgp") {
                return Err(config
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("no BGP configuration")
                    .to_string());
            }
            Ok((config, received(s.get("routes").unwrap_or_default())?))
        });
        match read {
            Err(e) => unreached.push(format!("the DPU of {}: {e}", sc.host_name)),
            Ok((config, routes)) => match judge(&want, &config, &routes) {
                Ok(text) => held.push(format!("{}: {text}", sc.host_name)),
                Err(p) => fails.push(format!("{}: {}", sc.host_name, p.join("; "))),
            },
        }
    }
    let note = frr::deferred_note(&dpus.deferred);
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{}{note}", fails.join("; ")),
            fix: "the `fnn` block of the control-plane DPU site yaml (the route targets the DPU \
                  imports and exports), or the route targets the ToR advertises to the DPU"
                .to_string(),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!(
            "could not read the route targets of {}",
            unreached.join("; ")
        ));
    }
    Ok(Outcome::Pass(format!("{}{note}", held.join("; "))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::frr::real;
    use crate::fixture::Example;

    /// What FRR 9.1 printed for a VRF's route targets (one given as `both` is printed as an
    /// import and an export), with the VRF and the export ASN of the example.
    fn config() -> String {
        format!(
            "Building configuration...\n\nrouter bgp 4244766861\n bgp router-id 10.0.0.2\nexit\n!\n{}\n",
            real("running-config: route targets of a VRF")
                .replace("vpc_60000", "vpc_60020")
                .replace("4244766860:50100", "65034:50100")
        )
    }

    /// EVPN routes as FRR prints them (written by hand: a VRF device is not available in the
    /// containers, so no type 5 route could be captured), each with its extended communities.
    fn routes(rts: &[&str]) -> String {
        let paths: Vec<String> = rts
            .iter()
            .enumerate()
            .map(|(n, rt)| {
                format!(
                    r#""[5]:[0]:[24]:[10.9.{n}.0]":{{"prefix":"[5]:[0]:[24]:[10.9.{n}.0]","prefixLen":352,"paths":[[{{"valid":true,"peerId":"p0_if","extendedCommunity":{{"string":"RT:{rt} ET:8 Rmac:aa:bb:cc:dd:ee:ff"}}}}]]}}"#
                )
            })
            .collect();
        format!(
            r#"{{"65034:60020":{{"rd":"65034:60020",{}, "numPrefix":{}}},"numPrefix":{},"numPaths":{}}}"#,
            paths.join(","),
            rts.len(),
            rts.len(),
            rts.len()
        )
    }

    fn want(example: &Example) -> Expected {
        example.with_ctx(|ctx| expected(ctx.sd, 65034).unwrap().unwrap())
    }

    /// The route targets of the example, read from FRR's real configuration text: the VRF's
    /// imports and exports are what it prints, `both` having been split.
    #[test]
    fn the_vrf_route_targets_come_from_the_running_configuration() {
        let (imports, exports) = configured(&config(), "vpc_60020").unwrap();
        assert_eq!(
            imports.into_iter().collect::<Vec<_>>(),
            ["65034:50100", "65034:50400", "65034:7", "65034:900"]
        );
        assert_eq!(
            exports.into_iter().collect::<Vec<_>>(),
            ["65034:50100", "65034:7"]
        );
        assert_eq!(configured(&config(), "vpc_1"), None);
        // `vpc_600` is not `vpc_60020`: the header must end with the whole VRF name.
        assert_eq!(configured(&config(), "vpc_600"), None);
    }

    #[test]
    fn received_routes_are_read_wherever_the_json_puts_their_communities() {
        assert_eq!(
            received(&routes(&["65034:900", "65034:50400"])).unwrap(),
            BTreeSet::from(["65034:50400".to_string(), "65034:900".to_string()])
        );
        // The empty table FRR prints.
        assert!(
            received("{\"numPrefix\":0,\"numPaths\":0}")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            received("% BGP instance not found\n").unwrap_err(),
            "% BGP instance not found"
        );
    }

    /// The judge over each way the DPU can differ: all there passes; an import or the export
    /// missing is named with its meaning; no route for a target the DPU does not originate is
    /// named; a VRF FRR does not know is named.
    #[test]
    fn the_route_targets_are_judged_against_the_site_definition() {
        let example = Example::new();
        let want = want(&example);
        let all = received(&routes(&["65034:900", "65034:50400", "65034:50100"])).unwrap();
        assert_eq!(
            judge(&want, &config(), &all),
            Ok("vpc_60020 imports 65034:900, 65034:50400, 65034:50100, exports 65034:50100; routes received for 65034:900, 65034:50400".to_string())
        );
        let no_admin = received(&routes(&["65034:900"])).unwrap();
        assert_eq!(
            judge(&want, &config(), &no_admin).unwrap_err(),
            ["no EVPN route carries 65034:50400 (adminNetwork) toward the DPU"]
        );
        // The DPU's own export does not count as a route received: with no routes at all, both
        // the others are named and the site controller target is not.
        let none = BTreeSet::new();
        let problems = judge(&want, &config(), &none).unwrap_err();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(
            problems.iter().all(|p| !p.contains("siteController")),
            "{problems:?}"
        );

        let without_import = config().replace("  route-target import 65034:900\n", "");
        assert_eq!(
            judge(&want, &without_import, &all).unwrap_err(),
            ["vpc_60020 does not import 65034:900 (managedNodeBmc)"]
        );
        let without_export = config().replace("  route-target export 65034:50100\n", "");
        assert_eq!(
            judge(&want, &without_export, &all).unwrap_err(),
            ["vpc_60020 does not export 65034:50100 (siteController)"]
        );
        assert_eq!(
            judge(&want, "router bgp 1\nexit\n", &all).unwrap_err(),
            ["FRR has no BGP instance for the VRF vpc_60020"]
        );
    }

    /// A stand-in `ssh` for the example's DPUs: each prints `config` and `routes`.
    fn site(dir: &std::path::Path, config: &str, routes: &str) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "echo '@@nico-pre:config@@'\ncat <<'NICO_EOF'\n{config}\nNICO_EOF\necho '@@nico-pre:routes@@'\ncat <<'NICO_EOF'\n{routes}\nNICO_EOF\nprintf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    /// The whole check over the example, with the SMN on the DPU (the CP-DPU yaml has an `fnn`
    /// block): it passes, fails naming the controllers, and `run` skips when the SMN is on the ToR.
    #[test]
    fn the_check_reads_every_dpu_and_follows_the_smn_decision() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let all = routes(&["65034:900", "65034:50400"]);
            let outcome =
                probe::with_test_runner(site(dir.path(), &config(), &all), || run(ctx).unwrap());
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with("sc1: vpc_60020 imports 65034:900, 65034:50400, 65034:50100")
                    && text.contains("; sc3: vpc_60020"),
                "{text}"
            );
            let outcome = check(
                ctx.sd,
                true,
                65034,
                &site(dir.path(), &config(), "{\"numPrefix\":0,\"numPaths\":0}"),
            )
            .unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.starts_with(
                    "sc1: no EVPN route carries 65034:900 (managedNodeBmc) toward the DPU"
                ),
                "{observed}"
            );
            // The DPU's configuration is not FRR's: an error carrying its first line.
            let broken = dir.path().join("broken");
            std::fs::create_dir(&broken).unwrap();
            let err = check(
                ctx.sd,
                true,
                65034,
                &site(&broken, "% Unknown command", &all),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("the DPU of sc1: % Unknown command"), "{err}");
            assert!(matches!(
                check(ctx.sd, false, 65034, &Runner::default()).unwrap(),
                Outcome::Skip(w) if w.contains("SMN is not on the control-plane DPU")
            ));
        });
        // The SMN on the ToR (no `fnn` block in the site yaml, which the files then read as
        // ambiguous): the stated decision decides.
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "  dpu-in-the-site-controllers: BF3 DPU in DPU mode",
            "  dpu-in-the-site-controllers: BF3 DPU in DPU mode\n  smn: SMN on the ToR",
        );
        // A site yaml that is not there is no error: the check skips before it needs it.
        example.splice(
            "site-def.yaml",
            "cpDpuSiteYaml: ./control-plane-dpu/site.yaml",
            "cpDpuSiteYaml: ./nowhere/site.yaml",
        );
        example.with_ctx(|ctx| {
            let outcome = probe::with_test_runner(Runner::default(), || run(ctx).unwrap());
            assert!(
                matches!(&outcome, Outcome::Skip(w) if w.contains("not on the control-plane DPU")),
                "{outcome:?}"
            );
        });
    }

    /// A route target a local path carries is not a received one: the DPU exports the admin target
    /// itself in this case, so a local-only admin route must not satisfy the check, and one a
    /// peer also sends does.
    #[test]
    fn a_locally_originated_route_is_not_a_received_one() {
        let path = |peer: &str, rt: &str| {
            format!(
                r#"{{"valid":true,"peer":{{"peerId":"{peer}","routerId":"10.0.0.1"}},"extendedCommunity":{{"string":"RT:{rt} ET:8"}}}}"#
            )
        };
        let table = |paths: &[String]| {
            format!(
                r#"{{"65034:1":{{"[5]:[0]:[24]:[10.0.0.0]":{{"paths":[[{}]]}}}}}}"#,
                paths.join(",")
            )
        };
        let local_only = table(&[
            path("0.0.0.0", "65034:50400"),
            path("169.254.0.1", "65034:900"),
        ]);
        let got = received(&local_only).unwrap();
        assert!(
            got.contains("65034:900") && !got.contains("65034:50400"),
            "{got:?}"
        );
        // A peer that also sends it makes it received.
        let with_peer = table(&[
            path("0.0.0.0", "65034:50400"),
            path("169.254.0.1", "65034:50400"),
            path("169.254.0.1", "65034:900"),
        ]);
        let got = received(&with_peer).unwrap();
        assert!(
            got.contains("65034:50400") && got.contains("65034:900"),
            "{got:?}"
        );
        // The peer as a field of the path, and the IPv6 form of a local path.
        let flat = r#"[{"peerId":"::","extendedCommunity":{"string":"RT:65034:50400"}},{"peerId":"fe80::1","extendedCommunity":{"string":"RT:65034:900"}}]"#;
        let got = received(flat).unwrap();
        assert_eq!(got.iter().cloned().collect::<Vec<_>>(), ["65034:900"]);
    }
}
