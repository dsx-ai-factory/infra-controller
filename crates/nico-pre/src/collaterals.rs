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

//! Loaders for the collaterals: the configuration files the site definition names under
//! `collaterals`, read the way NICo's own tooling reads them. A loader returns an error for a
//! file that is missing or does not parse; the harness turns that into the row of the check
//! that asked, and `config.collaterals.present` is the row that reports absence on purpose.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use eyre::{Context as _, ContextCompat as _};
use ipnet::IpNet;
use serde::Deserialize;

use crate::harness::Ctx;

/// The Core values file: the umbrella chart's values carrying the NICo TOML.
pub(crate) struct CoreValues {
    pub(crate) path: PathBuf,
    /// The TOML under `nico-api.siteConfig.nicoApiSiteConfig`, parsed.
    pub(crate) toml: toml::Table,
    /// Every `loadBalancerIPs` annotation (either spelling), by the values path that
    /// carries it (`nico-dhcp.externalService`), one entry per address.
    pub(crate) vips: Vec<(String, IpAddr)>,
    /// Every `metallb.universe.tf/address-pool` annotation, by the values path that
    /// carries it: the pool the Service asks to be served from.
    pub(crate) vip_pools: Vec<(String, String)>,
    /// `loadBalancerIPs` annotations MetalLB would refuse or not read, each with its values
    /// path: the MetalLB row's finding, so the other readers of the file still load it.
    pub(crate) vip_errors: Vec<String>,
    /// `loadBalancerIPs` pins whose assignability the cluster decides (a `PreferDualStack`
    /// Service with one listed family is single- or dual-stack by the cluster), each with
    /// its values path: compared as written, reported as not verified.
    pub(crate) vip_notes: Vec<String>,
    /// The values file as written, for the rules setup.sh applies to its text.
    pub(crate) values_text: String,
    /// The same file as a tree, for the keys beside the TOML, parsed from the same text.
    pub(crate) tree: Values,
}

pub(crate) fn core_values(ctx: &Ctx) -> eyre::Result<CoreValues> {
    let path = ctx.resolve(&ctx.sd.collaterals.core_values);
    let values_text = std::fs::read_to_string(&path)
        .wrap_err_with(|| format!("{}: not readable", path.display()))?;
    // Parsed from the same text the setup rules scan, so the two never disagree.
    let values: serde_yaml::Value = parse_yaml(&path, &values_text)?;
    let toml = core_toml_of(&path, &values)?;
    let mut vips = Vec::new();
    let mut bad = Vec::new();
    let mut notes = Vec::new();
    collect_vips(
        &values,
        String::new(),
        &mut vips,
        &mut bad,
        &mut notes,
        None,
    );
    let mut vip_pools = Vec::new();
    collect_pool_requests(&values, String::new(), &mut vip_pools);
    Ok(CoreValues {
        tree: Values {
            path: path.clone(),
            root: values,
        },
        path,
        toml,
        vips,
        vip_pools,
        vip_errors: bad,
        vip_notes: notes,
        values_text,
    })
}

/// The NICo TOML alone, for a check that compares nothing about the VIPs: a VIP
/// annotation MetalLB would refuse is that check's own row, not a reason to say nothing
/// about the TOML.
pub(crate) fn core_toml(ctx: &Ctx) -> eyre::Result<(PathBuf, toml::Table)> {
    let path = ctx.resolve(&ctx.sd.collaterals.core_values);
    let values = read_yaml(&path)?;
    let toml = core_toml_of(&path, &values)?;
    Ok((path, toml))
}

/// The NICo TOML inside the Core values, the global file merged under the site's.
fn core_toml_of(path: &Path, values: &serde_yaml::Value) -> eyre::Result<toml::Table> {
    // setup.sh hands the file to the umbrella chart, which nests the nico-api subchart's
    // values under `nico-api`. Helm does not hand a top-level `siteConfig` to the subchart:
    // one at the top is the subchart's own layout, whose TOML this deployment never reads.
    let layout = "nico-api.siteConfig.nicoApiSiteConfig";
    let Some(root) = values.get("nico-api") else {
        if values.get("siteConfig").is_some() {
            eyre::bail!(
                "{}: siteConfig is at the top level, the nico-api chart's own layout; setup.sh installs the umbrella chart, which reads the subchart's values under `nico-api:`, so this TOML would not be deployed",
                path.display()
            );
        }
        eyre::bail!("{}: no TOML under {layout}", path.display());
    };
    // The chart renders the TOML only while `siteConfig.enabled` is true (its default).
    let site_config = root.get("siteConfig");
    // `null` too: Helm drops the key, which the chart's gate reads as unset.
    let off = match site_config.and_then(|c| c.get("enabled")) {
        Some(serde_yaml::Value::Null) => {
            Some("null (Helm drops the key, which the chart reads as unset)")
        }
        Some(v) if v.as_bool() == Some(false) => Some("false"),
        _ => None,
    };
    if let Some(shown) = off {
        eyre::bail!(
            "{}: siteConfig.enabled is {shown}, so the NICo TOML is not deployed",
            path.display()
        );
    }
    let text = site_config
        .and_then(|c| c.get("nicoApiSiteConfig"))
        .and_then(serde_yaml::Value::as_str)
        .wrap_err_with(|| format!("{}: no TOML under {layout}", path.display()))?;
    // nico-api merges the site TOML over the global one, key by key: `configFiles.nicoApiConfig`
    // when the values carry one (the chart's built-in file has no site tables), then the site.
    let mut toml = toml::Table::new();
    match root.get("configFiles").and_then(|c| c.get("nicoApiConfig")) {
        None | Some(serde_yaml::Value::Null) => {}
        Some(global) => {
            // The chart renders the key as text (`nindent`): any other type does not install.
            let Some(global) = global.as_str() else {
                eyre::bail!(
                    "{}: configFiles.nicoApiConfig is not a string",
                    path.display()
                );
            };
            if !global.trim().is_empty() {
                let parsed = parse_toml(path, "global ", global)?;
                merge_toml(&mut toml, parsed);
            }
        }
    }
    let site = parse_toml(path, "", text)?;
    merge_toml(&mut toml, site);
    Ok(toml)
}

/// `from` merged over `into` as nico-api merges its global and site TOML: tables key by
/// key, any other value replaced.
pub(crate) fn merge_toml(into: &mut toml::Table, from: toml::Table) {
    for (key, value) in from {
        match (into.get_mut(&key), value) {
            (Some(toml::Value::Table(a)), toml::Value::Table(b)) => merge_toml(a, b),
            (_, value) => {
                into.insert(key, value);
            }
        }
    }
}

/// The annotation that pins a Service's VIPs, first in the spelling MetalLB 0.14.5, the
/// release setup.sh installs, reads. The `metallb.io` spelling arrived with MetalLB 0.14.9
/// and pins nothing on the installed release.
pub(crate) const LB_ANNOTATIONS: [&str; 2] = [
    "metallb.universe.tf/loadBalancerIPs",
    "metallb.io/loadBalancerIPs",
];

/// Every `loadBalancerIPs` annotation, one entry per address; an entry that is not an
/// address goes to `bad` with its path, since MetalLB would refuse the whole request.
/// The umbrella chart's conditional subcharts with the default of their `enabled` condition;
/// every other subchart deploys whatever a top-level `enabled` says.
const CONDITIONAL_CHARTS: &[(&str, bool)] = &[
    ("nico-dsx-exchange-consumer", true),
    ("nico-ntp", true),
    ("unbound", false),
    ("nico-machine-a-tron", false),
    ("nico-postgres-exporter", false),
];

/// Whether a Service mapping has a `type` MetalLB never allocates a VIP to. The charts
/// default an omitted or empty `type` to `LoadBalancer`, which MetalLB serves.
pub(crate) fn serves_no_vip(m: &serde_yaml::Mapping) -> bool {
    m.get("type")
        .and_then(serde_yaml::Value::as_str)
        .is_some_and(|t| !t.is_empty() && t != "LoadBalancer")
}

/// Whether a mapping is a block the deployment leaves unrendered: a conditional subchart
/// whose `enabled` (or the umbrella chart's default for it) is false, or an
/// `externalService` / `v6ExternalService` block without `enabled: true`, since every chart
/// defaults that key to false. Any other `enabled` changes nothing Helm renders.
fn service_off(m: &serde_yaml::Mapping, at: &str) -> bool {
    let enabled = m.get("enabled").and_then(serde_yaml::Value::as_bool);
    if !at.contains('.') && !at.contains('[') {
        return CONDITIONAL_CHARTS
            .iter()
            .any(|(chart, default)| *chart == at && !enabled.unwrap_or(*default));
    }
    let service_block = at
        .rsplit('.')
        .next()
        .is_some_and(|k| k == "externalService" || k == "v6ExternalService");
    service_block && enabled != Some(true)
}

/// `families` is the address families the enclosing Service renders (`true` for IPv4),
/// from the nearest `ipFamilies` list above, with whether it is dual-stack (two families
/// and a `*DualStack` policy, when a pin must hold one address of each); `None` leaves the
/// charts' default, IPv4 for every Service but the DHCPv6 relay (`v6ExternalService`),
/// which is IPv6.
/// The address families of a Service's load-balancer IP, as Kubernetes renders them from
/// `ipFamilyPolicy` and `ipFamilies`: the families MetalLB may assign (`true` for IPv4),
/// whether a pin must hold one of each, and the one family a `PreferDualStack` Service
/// lists, which a pin must hold whatever else it adds.
#[derive(Clone, Debug)]
struct Families {
    rendered: Vec<bool>,
    dual: bool,
    requested: Option<bool>,
}

fn collect_vips(
    v: &serde_yaml::Value,
    at: String,
    out: &mut Vec<(String, IpAddr)>,
    bad: &mut Vec<String>,
    notes: &mut Vec<String>,
    families: Option<Families>,
) {
    match v {
        serde_yaml::Value::Mapping(m) => {
            // The charts render `ipFamilyPolicy` only when the values give one (unbound's
            // writes `SingleStack` by default); a Service without one is `SingleStack` to
            // Kubernetes (the API server's default for every Service but a headless,
            // selectorless one).
            let written = m.get("ipFamilyPolicy").and_then(serde_yaml::Value::as_str);
            let policy = written.unwrap_or("SingleStack");
            let dual_policy = policy.ends_with("DualStack");
            let require_dual = policy == "RequireDualStack";
            let listed: Vec<bool> = m
                .get("ipFamilies")
                .and_then(serde_yaml::Value::as_sequence)
                .into_iter()
                .flatten()
                .filter_map(serde_yaml::Value::as_str)
                .map(|f| f.eq_ignore_ascii_case("IPv4"))
                .collect();
            // Two families under `SingleStack`, written or defaulted, is a Service
            // Kubernetes refuses to create: the pin under it is never assigned.
            if listed.len() >= 2 && policy == "SingleStack" {
                bad.push(format!(
                    "{at} (ipFamilies lists two families under ipFamilyPolicy SingleStack{}, which Kubernetes refuses; the Service is not created)",
                    if written.is_some() {
                        ""
                    } else {
                        ", the default when the chart renders none"
                    }
                ));
                return;
            }
            let families = (!listed.is_empty())
                .then(|| {
                    let list = listed.clone();
                    // One listed family under a dual-stack policy: a dual-stack cluster
                    // adds the other.
                    let listed = list.len();
                    let rendered = if listed == 1 && dual_policy {
                        vec![list[0], !list[0]]
                    } else {
                        list.clone()
                    };
                    // A pin must hold both families when the policy requires them, or
                    // when both are listed (inferred or `PreferDualStack`). One listed
                    // family under `PreferDualStack` is the family the Service asks for
                    // on any cluster: the pin must hold it; whether it may add the other
                    // the cluster decides, so the count is reported, not confirmed.
                    let dual = rendered.len() >= 2 && (require_dual || listed >= 2);
                    Families {
                        rendered,
                        dual,
                        requested: (listed == 1 && dual_policy && !require_dual).then_some(list[0]),
                    }
                })
                // `RequireDualStack` with no list: both families, IPv4 first.
                .or_else(|| {
                    require_dual.then(|| Families {
                        rendered: vec![true, false],
                        dual: true,
                        requested: None,
                    })
                })
                .or(families);
            // A Service switched off is not rendered, so MetalLB never reads its annotation;
            // one of another type than LoadBalancer is rendered but never allocated a VIP.
            if service_off(m, &at) || serves_no_vip(m) {
                return;
            }
            for (k, v) in m {
                let Some(key) = k.as_str() else { continue };
                // The installed MetalLB reads one spelling; the other pins nothing, which
                // is a defect unless the read spelling is there too.
                if key == LB_ANNOTATIONS[1] {
                    // Empty, it is the charts' placeholder in either spelling: no VIP.
                    // (Whitespace alone is a request MetalLB trims and refuses.)
                    if v.as_str().is_some_and(str::is_empty) {
                        continue;
                    }
                    // The read spelling absent, or empty (no request to MetalLB): the VIP
                    // this key names is not pinned.
                    match m.get(LB_ANNOTATIONS[0]).and_then(serde_yaml::Value::as_str) {
                        None => bad.push(format!(
                            "{} ({key} is not read by MetalLB 0.14.5; spell it {})",
                            at.trim_end_matches(".annotations"),
                            LB_ANNOTATIONS[0]
                        )),
                        Some("") => bad.push(format!(
                            "{} ({key} is not read by MetalLB 0.14.5 and {} is empty; set the VIP there)",
                            at.trim_end_matches(".annotations"),
                            LB_ANNOTATIONS[0]
                        )),
                        Some(_) => {}
                    }
                    continue;
                }
                if key == LB_ANNOTATIONS[0] {
                    let here = at.trim_end_matches(".annotations").to_string();
                    let Some(text) = v.as_str() else {
                        bad.push(format!("{here} (not a string)"));
                        continue;
                    };
                    // Exactly empty, the annotation is the charts' placeholder: no request.
                    if text.is_empty() {
                        continue;
                    }
                    // MetalLB parses every comma-separated entry and rejects an empty one
                    // (`10.0.0.1,`); an entirely empty value is the charts' placeholder.
                    if !text.is_empty() && text.split(',').any(|s| s.trim().is_empty()) {
                        bad.push(format!("{here} (an empty entry in `{text}`)"));
                        continue;
                    }
                    let mut ips: Vec<IpAddr> = Vec::new();
                    let mut unparsed = false;
                    for ip in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        match ip.parse::<IpAddr>() {
                            // MetalLB reads an IPv4-mapped address (`::ffff:a.b.c.d`) as IPv4.
                            Ok(ip) => ips.push(ip.to_canonical()),
                            Err(_) => {
                                unparsed = true;
                                bad.push(format!("{here} `{ip}`"));
                            }
                        }
                    }
                    // A request MetalLB refuses pins nothing: none of its addresses counts.
                    if unparsed {
                        continue;
                    }
                    // One address per family: MetalLB refuses a request for two of one.
                    let v4 = ips.iter().filter(|ip| ip.is_ipv4()).count();
                    if v4 > 1 || ips.len() - v4 > 1 {
                        bad.push(format!(
                            "{here} (`{text}` asks for two addresses of one family; one per family at most)"
                        ));
                        continue;
                    }
                    // MetalLB refuses an address of a family the Service does not render:
                    // the charts render IPv4 single-stack Services unless `ipFamilies`
                    // says otherwise, the DHCPv6 relay IPv6.
                    // nico-dhcp's external Service is rendered IPv4 single-stack and its
                    // DHCPv6 relay IPv6, whatever their values say (the chart hard-codes
                    // both).
                    let hard_coded =
                        here == "nico-dhcp.externalService" || here.ends_with("v6ExternalService");
                    let Families {
                        rendered,
                        dual,
                        requested,
                    } = if here == "nico-dhcp.externalService" {
                        Families {
                            rendered: vec![true],
                            dual: false,
                            requested: None,
                        }
                    } else if here.ends_with("v6ExternalService") {
                        Families {
                            rendered: vec![false],
                            dual: false,
                            requested: None,
                        }
                    } else {
                        families.clone().unwrap_or_else(|| Families {
                            rendered: vec![!here.ends_with("v6ExternalService")],
                            dual: false,
                            requested: None,
                        })
                    };
                    if let Some(ip) = ips.iter().find(|ip| !rendered.contains(&ip.is_ipv4())) {
                        // A hard-coded family has no `ipFamilies` to widen it.
                        let remedy = if hard_coded {
                            "pin an address of that family; the chart fixes the Service's family"
                        } else {
                            "set its ipFamilies, or pin an address of that family"
                        };
                        bad.push(format!(
                            "{here} ({ip} is IPv{} while the Service renders IPv{} only; {remedy})",
                            if ip.is_ipv4() { "4" } else { "6" },
                            rendered
                                .iter()
                                .map(|v4| if *v4 { "4" } else { "6" })
                                .collect::<Vec<_>>()
                                .join("/IPv")
                        ));
                        continue;
                    }
                    // A dual-stack Service takes one address of each family: MetalLB
                    // refuses a request that covers one.
                    if dual
                        && !(ips.iter().any(|ip| ip.is_ipv4()) && ips.iter().any(|ip| ip.is_ipv6()))
                    {
                        bad.push(format!(
                            "{here} (`{text}` pins one family while the Service is dual-stack; pin one address of each family)"
                        ));
                        continue;
                    }
                    // The one family a `PreferDualStack` Service lists is the family of
                    // its first cluster IP on any cluster: a pin without an address of it
                    // cannot be assigned. Whether the Service gets a second cluster IP the
                    // cluster decides, and MetalLB matches the pin's families to the
                    // cluster IPs' exactly: one address is assigned on a single-stack
                    // cluster only, two on a dual-stack one only. Compared as written,
                    // reported as not verified.
                    if let Some(v4) = requested {
                        let (asked, other) = if v4 { ("4", "6") } else { ("6", "4") };
                        if !ips.iter().any(|ip| ip.is_ipv4() == v4) {
                            bad.push(format!(
                                "{here} (`{text}` has no IPv{asked} address while the Service lists IPv{asked} as its family; pin one of that family, an IPv{other} address beside it at most)"
                            ));
                            continue;
                        }
                        notes.push(format!(
                            "{here} (`{text}` pins {} while the Service is PreferDualStack with IPv{asked} alone listed: MetalLB assigns it on a {} cluster and refuses it on a {} one; which this cluster is, is not verified here)",
                            if ips.len() == 1 {
                                "one address"
                            } else {
                                "one address of each family"
                            },
                            if ips.len() == 1 { "single-stack" } else { "dual-stack" },
                            if ips.len() == 1 { "dual-stack" } else { "single-stack" },
                        ));
                    }
                    out.extend(ips.into_iter().map(|ip| (here.clone(), ip)));
                } else {
                    let next = if at.is_empty() {
                        key.to_string()
                    } else {
                        format!("{at}.{key}")
                    };
                    let v = &rendered_per_pod(&at, key, m, v);
                    collect_vips(v, next, out, bad, notes, families.clone());
                }
            }
        }
        serde_yaml::Value::Sequence(items) => {
            for (i, item) in items.iter().enumerate() {
                collect_vips(
                    item,
                    format!("{at}[{i}]"),
                    out,
                    bad,
                    notes,
                    families.clone(),
                );
            }
        }
        _ => {}
    }
}

/// Every `metallb.universe.tf/address-pool` annotation on a Service MetalLB would serve, by
/// the values path that carries it, as `collect_vips` walks the same tree.
fn collect_pool_requests(v: &serde_yaml::Value, at: String, out: &mut Vec<(String, String)>) {
    match v {
        serde_yaml::Value::Mapping(m) => {
            if service_off(m, &at) || serves_no_vip(m) {
                return;
            }
            for (k, v) in m {
                let Some(key) = k.as_str() else { continue };
                if key == "metallb.universe.tf/address-pool" {
                    // MetalLB 0.14.5 applies the pool constraint only when the annotation
                    // is non-empty; an empty one is no request.
                    if let Some(pool) = v.as_str().filter(|p| !p.is_empty()) {
                        out.push((
                            at.trim_end_matches(".annotations").to_string(),
                            pool.to_string(),
                        ));
                    }
                    continue;
                }
                let next = if at.is_empty() {
                    key.to_string()
                } else {
                    format!("{at}.{key}")
                };
                let v = &rendered_per_pod(&at, key, m, v);
                collect_pool_requests(v, next, out);
            }
        }
        serde_yaml::Value::Sequence(items) => {
            for (i, item) in items.iter().enumerate() {
                collect_pool_requests(item, format!("{at}[{i}]"), out);
            }
        }
        _ => {}
    }
}

/// nico-dns renders one Service per replica and reads `perPodAnnotations[i]` for those
/// indexes only: an entry beyond `replicas` (the chart's default, 2) reaches no Service, so
/// the walkers do not read it. Any other value is returned as is.
fn rendered_per_pod(
    at: &str,
    key: &str,
    chart: &serde_yaml::Mapping,
    v: &serde_yaml::Value,
) -> serde_yaml::Value {
    if at != "nico-dns" || key != "externalService" {
        return v.clone();
    }
    // The chart renders the count with `int`, so `"1"` is one replica too.
    let replicas = chart
        .get("replicas")
        .and_then(|r| {
            r.as_u64()
                .or_else(|| r.as_str().and_then(|t| t.trim().parse::<u64>().ok()))
        })
        .unwrap_or(2) as usize;
    let mut v = v.clone();
    if let Some(items) = v
        .get_mut("perPodAnnotations")
        .and_then(serde_yaml::Value::as_sequence_mut)
    {
        items.truncate(replicas);
    }
    v
}

/// The MetalLB site configuration: a multi-document YAML of `IPAddressPool`, `BGPPeer`,
/// `BGPAdvertisement` and `L2Advertisement` objects.
pub(crate) struct MetallbConfig {
    pub(crate) path: PathBuf,
    pub(crate) pools: Vec<Pool>,
    pub(crate) peers: Vec<Peer>,
    /// The `BGPAdvertisement`s.
    pub(crate) advertisements: Vec<Advertisement>,
    /// The `L2Advertisement`s; MetalLB announces a pool over L2 only when one covers it.
    pub(crate) l2_advertisements: Vec<Advertisement>,
}

/// A `BGPAdvertisement`: without it MetalLB announces nothing over BGP.
pub(crate) struct Advertisement {
    pub(crate) name: String,
    /// `spec.ipAddressPools`; `None` means every pool.
    pub(crate) pools: Option<Vec<String>>,
    /// `spec.ipAddressPoolSelectors` present; a selector with no requirement (`{}`)
    /// selects every pool.
    pub(crate) has_selectors: bool,
    pub(crate) selects_all: bool,
    /// Each selector as a label selector (`matchLabels` and the four `matchExpressions`
    /// operators), evaluated against a pool's labels.
    pub(crate) selectors: Vec<PoolSelector>,
    /// A selector this tool cannot read (a malformed entry or an operator Kubernetes does
    /// not define): which pools it reaches is then unknown.
    pub(crate) unevaluable: bool,
    /// `spec.nodeSelectors` or `spec.peers` present: from which nodes, or to which peers,
    /// it announces is not evaluated here, so its coverage of any pool is unknown.
    pub(crate) restricted: bool,
    /// `spec.aggregationLength` / `aggregationLengthV6` when stated; MetalLB refuses an
    /// advertisement whose length is shorter than a selected pool's prefix.
    pub(crate) aggregation_length: Option<u8>,
    pub(crate) aggregation_length_v6: Option<u8>,
}

/// What an advertisement says about one pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Coverage {
    /// Named in `ipAddressPools`, or every pool because the advertisement names none and
    /// has no selectors.
    Named,
    /// Selected by label, which this tool does not evaluate.
    Unknown,
    No,
}

/// One `ipAddressPoolSelectors` entry: a Kubernetes label selector.
#[derive(PartialEq, Eq)]
pub(crate) struct PoolSelector {
    pub(crate) match_labels: std::collections::BTreeMap<String, String>,
    pub(crate) expressions: Vec<LabelExpression>,
}

/// One `matchExpressions` entry.
#[derive(PartialEq, Eq)]
pub(crate) struct LabelExpression {
    pub(crate) key: String,
    pub(crate) operator: LabelOperator,
    pub(crate) values: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LabelOperator {
    In,
    NotIn,
    Exists,
    DoesNotExist,
}

impl PoolSelector {
    /// Whether the selector selects a pool with `labels`, as Kubernetes evaluates it.
    fn selects(&self, labels: &std::collections::BTreeMap<String, String>) -> bool {
        self.match_labels
            .iter()
            .all(|(k, v)| labels.get(k) == Some(v))
            && self.expressions.iter().all(|e| match e.operator {
                LabelOperator::In => labels.get(&e.key).is_some_and(|v| e.values.contains(v)),
                LabelOperator::NotIn => !labels.get(&e.key).is_some_and(|v| e.values.contains(v)),
                LabelOperator::Exists => labels.contains_key(&e.key),
                LabelOperator::DoesNotExist => !labels.contains_key(&e.key),
            })
    }
}

impl Advertisement {
    /// Whether a selector of the advertisement selects `pool` by its labels.
    pub(crate) fn selects_by_label(&self, pool: &Pool) -> bool {
        self.selectors.iter().any(|sel| sel.selects(&pool.labels))
    }

    pub(crate) fn covers(&self, pool: &Pool) -> Coverage {
        // Whether the advertisement can select the pool at all comes first: one that
        // names other pools says nothing about this one, restricted or not.
        let eligible = match &self.pools {
            Some(list) if list.contains(&pool.name) => Coverage::Named,
            None if !self.has_selectors => Coverage::Named,
            _ if self.selects_all || self.selects_by_label(pool) => Coverage::Named,
            _ if self.unevaluable => Coverage::Unknown,
            _ => return Coverage::No,
        };
        if self.restricted {
            Coverage::Unknown
        } else {
            eligible
        }
    }
}

pub(crate) struct Pool {
    pub(crate) name: String,
    /// `metadata.labels`, which an advertisement's `matchLabels` selects by.
    pub(crate) labels: std::collections::BTreeMap<String, String>,
    pub(crate) addresses: Vec<Addresses>,
    /// `spec.autoAssign` (default true): false keeps the pool for Services that pin an
    /// address in it or request it by name.
    pub(crate) auto_assign: bool,
    /// `spec.avoidBuggyIPs`: MetalLB then withholds IPv4 addresses ending in .0 or .255.
    pub(crate) avoid_buggy_ips: bool,
    /// `spec.serviceAllocation` is stated: MetalLB then serves the pool to the namespaces
    /// and Services it selects alone, which the checks do not evaluate.
    pub(crate) service_allocation: bool,
}

impl Pool {
    /// Whether `ip` lies in the pool's spans, withheld or not.
    pub(crate) fn contains(&self, ip: IpAddr) -> bool {
        self.addresses.iter().any(|a| a.contains(ip))
    }

    /// Whether MetalLB hands `ip` out from this pool: in a span and not withheld.
    pub(crate) fn hands_out(&self, ip: IpAddr) -> bool {
        let buggy = match ip {
            IpAddr::V4(v4) => matches!(v4.octets()[3], 0 | 255),
            IpAddr::V6(_) => false,
        };
        self.contains(ip) && !(self.avoid_buggy_ips && buggy)
    }
}

/// One entry of `IPAddressPool.spec.addresses`: a CIDR, or `first-last`.
pub(crate) enum Addresses {
    Net(IpNet),
    Range(IpAddr, IpAddr),
}

impl std::fmt::Display for Addresses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Addresses::Net(n) => write!(f, "{n}"),
            Addresses::Range(a, b) => write!(f, "{a}-{b}"),
        }
    }
}

impl Addresses {
    /// The entry as a closed interval over one family's address space.
    fn span(&self) -> (bool, u128, u128) {
        let key = |ip: IpAddr| match ip {
            IpAddr::V4(v4) => u128::from(u32::from(v4)),
            IpAddr::V6(v6) => u128::from(v6),
        };
        match self {
            Addresses::Net(n) => (
                matches!(n, IpNet::V4(_)),
                key(n.network()),
                key(n.broadcast()),
            ),
            Addresses::Range(a, b) => (a.is_ipv4(), key(*a), key(*b)),
        }
    }

    /// Whether the two entries share an address; adjacent entries do not.
    pub(crate) fn intersects(&self, other: &Addresses) -> bool {
        let (f1, a1, b1) = self.span();
        let (f2, a2, b2) = other.span();
        f1 == f2 && a1.max(a2) <= b1.min(b2)
    }

    fn parse(text: &str) -> eyre::Result<Self> {
        if let Some((a, b)) = text.split_once('-') {
            // MetalLB reads an IPv4-mapped end (`::ffff:a.b.c.d`) as IPv4.
            let (a, b): (IpAddr, IpAddr) = (
                a.trim().parse::<IpAddr>()?.to_canonical(),
                b.trim().parse::<IpAddr>()?.to_canonical(),
            );
            // MetalLB refuses a range whose first address follows its last; equal ends are
            // one address.
            if a.is_ipv4() != b.is_ipv4() || a > b {
                eyre::bail!("range {text} is reversed or mixes families");
            }
            Ok(Addresses::Range(a, b))
        } else {
            // MetalLB hands a CIDR to the parser as written: a blank around it is refused.
            Ok(Addresses::Net(text.parse()?))
        }
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match self {
            // MetalLB reads an IPv4-mapped CIDR (`::ffff:a.b.c.d/120`) as IPv4: the pin
            // is taken to the CIDR's family before the comparison.
            Addresses::Net(n) => {
                let ip = match (n, ip) {
                    (IpNet::V6(_), IpAddr::V4(v4)) => IpAddr::V6(v4.to_ipv6_mapped()),
                    (IpNet::V4(_), IpAddr::V6(v6)) => v6.to_canonical(),
                    _ => ip,
                };
                n.contains(&ip)
            }
            Addresses::Range(a, b) => {
                if a.is_ipv4() != ip.is_ipv4() || b.is_ipv4() != ip.is_ipv4() {
                    return false;
                }
                let key = |ip: IpAddr| match ip {
                    IpAddr::V4(v4) => u128::from(u32::from(v4)),
                    IpAddr::V6(v6) => u128::from(v6),
                };
                key(*a) <= key(ip) && key(ip) <= key(*b)
            }
        }
    }
}

pub(crate) struct Peer {
    pub(crate) name: String,
    pub(crate) my_asn: u32,
    pub(crate) peer_asn: u32,
    pub(crate) peer_address: IpAddr,
    /// Hostnames the `nodeSelectors` pin the peer to; empty means every node.
    pub(crate) hostnames: Vec<String>,
    /// Selector forms this tool does not evaluate (`NotIn`, `Exists`, other keys);
    /// a check reports them rather than guessing which nodes they select.
    pub(crate) unsupported_selectors: Vec<String>,
}

#[derive(Deserialize)]
struct Object {
    #[serde(rename = "apiVersion", default)]
    api_version: Option<String>,
    kind: String,
    #[serde(default)]
    metadata: Metadata,
    #[serde(default)]
    spec: serde_yaml::Value,
}

/// The API versions MetalLB serves each kind under; another version cannot be applied.
fn metallb_versions(kind: &str) -> &'static [&'static str] {
    match kind {
        "BGPPeer" => &["metallb.io/v1beta2", "metallb.io/v1beta1"],
        _ => &["metallb.io/v1beta1"],
    }
}

#[derive(Deserialize, Default)]
struct Metadata {
    #[serde(default)]
    name: String,
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default)]
    labels: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerSpec {
    #[serde(rename = "myASN")]
    my_asn: u32,
    #[serde(rename = "peerASN")]
    peer_asn: u32,
    peer_address: IpAddr,
    #[serde(default)]
    node_selectors: Vec<serde_yaml::Value>,
}

/// `None` when the site definition names no `metallbConfig`: another tool renders MetalLB.
pub(crate) fn metallb_config(ctx: &Ctx) -> eyre::Result<Option<MetallbConfig>> {
    let Some(rel) = &ctx.sd.collaterals.metallb_config else {
        return Ok(None);
    };
    let path = ctx.resolve(rel);
    let mut cfg = MetallbConfig {
        path: path.clone(),
        pools: Vec::new(),
        peers: Vec::new(),
        advertisements: Vec::new(),
        l2_advertisements: Vec::new(),
    };
    // In a kustomize directory a resource annotated `config.kubernetes.io/local-config`
    // is left out of the rendered output: MetalLB never receives it.
    let from_kustomization = path.is_dir();
    for path in metallb_files(&path)? {
        let text = std::fs::read_to_string(&path)
            .wrap_err_with(|| format!("reading {}", path.display()))?;
        for doc in serde_yaml::Deserializer::from_str(&text) {
            let mut value = serde_yaml::Value::deserialize(doc)
                .wrap_err_with(|| format!("parsing {}", path.display()))?;
            // Merge keys resolved, as Kubernetes' YAML reader resolves them.
            value
                .apply_merge()
                .wrap_err_with(|| format!("parsing {}", path.display()))?;
            if value.is_null() {
                continue;
            }
            // `kubectl apply` takes a `kind: List` too, Lists inside it included; its
            // items are documents of their own.
            let mut items = Vec::new();
            flatten_lists(value, &mut items);
            for value in items {
                if from_kustomization && is_local_config(&value) {
                    continue;
                }
                let obj: Object = serde_yaml::from_value(value)
                    .wrap_err_with(|| format!("{}: a document has no kind", path.display()))?;
                if matches!(
                    obj.kind.as_str(),
                    "IPAddressPool" | "BGPPeer" | "BGPAdvertisement" | "L2Advertisement"
                ) && !obj
                    .api_version
                    .as_deref()
                    .is_some_and(|v| metallb_versions(&obj.kind).contains(&v))
                {
                    eyre::bail!(
                        "{}: {} {} has apiVersion {}, MetalLB serves it as {}",
                        path.display(),
                        obj.kind,
                        obj.metadata.name,
                        obj.api_version.as_deref().unwrap_or("(absent)"),
                        metallb_versions(&obj.kind).join(" or ")
                    );
                }
                // setup.sh installs MetalLB in metallb-system, the only namespace its
                // controller reads; a resource stating another one is never seen. One
                // stating none takes the namespace kustomize or `kubectl -n` gives it.
                if let Some(ns) = obj.metadata.namespace.as_deref()
                    && matches!(
                        obj.kind.as_str(),
                        "IPAddressPool" | "BGPPeer" | "BGPAdvertisement" | "L2Advertisement"
                    )
                    && ns != "metallb-system"
                {
                    eyre::bail!(
                        "{}: {} {} is in namespace {ns}; MetalLB reads metallb-system only",
                        path.display(),
                        obj.kind,
                        obj.metadata.name
                    );
                }
                match obj.kind.as_str() {
                    "IPAddressPool" => {
                        let listed: Vec<String> = obj
                            .spec
                            .get("addresses")
                            .cloned()
                            .map(serde_yaml::from_value)
                            .transpose()?
                            .unwrap_or_default();
                        let addresses = listed
                            .iter()
                            .map(|a| Addresses::parse(a))
                            .collect::<eyre::Result<Vec<_>>>()
                            .wrap_err_with(|| {
                                format!(
                                    "{}: IPAddressPool {} addresses",
                                    path.display(),
                                    obj.metadata.name
                                )
                            })?;
                        // setup.sh's preflight refuses a pool with nothing to hand out.
                        eyre::ensure!(
                            !addresses.is_empty(),
                            "{}: IPAddressPool {} has no addresses",
                            path.display(),
                            obj.metadata.name
                        );
                        // MetalLB refuses a flag that is no boolean (`"false"` included);
                        // the default applies only when the flag is left out.
                        let flag = |key: &str, default: bool| -> eyre::Result<bool> {
                            match obj.spec.get(key) {
                                None | Some(serde_yaml::Value::Null) => Ok(default),
                                Some(serde_yaml::Value::Bool(b)) => Ok(*b),
                                Some(_) => Err(eyre::eyre!(
                                    "{}: IPAddressPool {} {key} is not a boolean, which MetalLB refuses",
                                    path.display(),
                                    obj.metadata.name
                                )),
                            }
                        };
                        let avoid_buggy_ips = flag("avoidBuggyIPs", false)?;
                        let auto_assign = flag("autoAssign", true)?;
                        let service_allocation = obj
                            .spec
                            .get("serviceAllocation")
                            .is_some_and(|v| !v.is_null());
                        // Two documents of one kind and name are one Kubernetes object:
                        // the second replaces the first when applied, so a VIP in the
                        // first range would pass here and stay unassigned.
                        eyre::ensure!(
                            !cfg.pools.iter().any(|p| p.name == obj.metadata.name),
                            "{}: IPAddressPool {} is defined twice",
                            path.display(),
                            obj.metadata.name
                        );
                        cfg.pools.push(Pool {
                            name: obj.metadata.name,
                            labels: obj.metadata.labels,
                            addresses,
                            auto_assign,
                            avoid_buggy_ips,
                            service_allocation,
                        });
                    }
                    "BGPPeer" => {
                        let mut unsupported = Vec::new();
                        let spec: PeerSpec =
                            serde_yaml::from_value(obj.spec).wrap_err_with(|| {
                                format!("{}: BGPPeer {}", path.display(), obj.metadata.name)
                            })?;
                        // Two documents of one kind and name are one object: the second
                        // replaces the first when applied.
                        eyre::ensure!(
                            !cfg.peers.iter().any(|p| p.name == obj.metadata.name),
                            "{}: BGPPeer {} is defined twice",
                            path.display(),
                            obj.metadata.name
                        );
                        cfg.peers.push(Peer {
                            name: obj.metadata.name,
                            my_asn: spec.my_asn,
                            peer_asn: spec.peer_asn,
                            peer_address: spec.peer_address,
                            hostnames: selector_hostnames(&spec.node_selectors, &mut unsupported),
                            unsupported_selectors: unsupported,
                        });
                    }
                    kind @ ("BGPAdvertisement" | "L2Advertisement") => {
                        let pools: Option<Vec<String>> = obj
                            .spec
                            .get("ipAddressPools")
                            .cloned()
                            .map(serde_yaml::from_value)
                            .transpose()
                            .wrap_err_with(|| {
                                format!(
                                    "{}: {kind} {} ipAddressPools",
                                    path.display(),
                                    obj.metadata.name
                                )
                            })?;
                        // MetalLB refuses an advertisement naming a pool twice.
                        if let Some(names) = &pools {
                            for (i, n) in names.iter().enumerate() {
                                eyre::ensure!(
                                    !names[..i].contains(n),
                                    "{}: {kind} {} names IPAddressPool {n} twice, which MetalLB refuses",
                                    path.display(),
                                    obj.metadata.name
                                );
                            }
                        }
                        let list = if kind == "BGPAdvertisement" {
                            &mut cfg.advertisements
                        } else {
                            &mut cfg.l2_advertisements
                        };
                        // Two documents of one kind and name are one object: the second
                        // replaces the first when applied, so coverage the first states
                        // would be read here and gone from the cluster.
                        eyre::ensure!(
                            !list.iter().any(|a| a.name == obj.metadata.name),
                            "{}: {kind} {} is defined twice",
                            path.display(),
                            obj.metadata.name
                        );
                        // The list fields are lists in the API: a present value of another
                        // shape is refused by the CRD, so it is refused here, not read as
                        // "none" (which would widen the advertisement to every pool).
                        let list_len = |key: &str| -> eyre::Result<usize> {
                            match obj.spec.get(key) {
                                None | Some(serde_yaml::Value::Null) => Ok(0),
                                Some(serde_yaml::Value::Sequence(v)) => Ok(v.len()),
                                Some(_) => Err(eyre::eyre!(
                                    "{}: {kind} {} {key} is not a list",
                                    path.display(),
                                    obj.metadata.name
                                )),
                            }
                        };
                        // MetalLB refuses an advertisement naming a peer twice, as it
                        // refuses a pool named twice (`validateDuplicate` on `peers`).
                        if kind == "BGPAdvertisement"
                            && let Some(peers) = obj
                                .spec
                                .get("peers")
                                .and_then(serde_yaml::Value::as_sequence)
                        {
                            let names: Vec<&str> =
                                peers.iter().filter_map(serde_yaml::Value::as_str).collect();
                            for (i, n) in names.iter().enumerate() {
                                eyre::ensure!(
                                    !names[..i].contains(n),
                                    "{}: {kind} {} names BGPPeer {n} twice, which MetalLB refuses",
                                    path.display(),
                                    obj.metadata.name
                                );
                            }
                        }
                        // An empty list is the same as none: MetalLB then applies the
                        // advertisement to every pool.
                        let has_selectors = list_len("ipAddressPoolSelectors")? > 0;
                        let mut selectors: Vec<PoolSelector> = Vec::new();
                        let mut unevaluable = false;
                        for sel in obj
                            .spec
                            .get("ipAddressPoolSelectors")
                            .and_then(serde_yaml::Value::as_sequence)
                            .into_iter()
                            .flatten()
                        {
                            match pool_selector(sel) {
                                // MetalLB refuses the same selector twice.
                                Ok(s) if selectors.contains(&s) => {
                                    eyre::bail!(
                                        "{}: {kind} {} lists the same ipAddressPoolSelectors entry twice, which MetalLB refuses",
                                        path.display(),
                                        obj.metadata.name
                                    );
                                }
                                Ok(s) => selectors.push(s),
                                Err(SelectorFault::Unreadable) => unevaluable = true,
                                Err(SelectorFault::Invalid(why)) => {
                                    eyre::bail!(
                                        "{}: {kind} {} ipAddressPoolSelectors: {why}, which MetalLB refuses",
                                        path.display(),
                                        obj.metadata.name
                                    );
                                }
                            }
                        }
                        // A selector with no requirement matches every pool: judged on the
                        // selectors as read, so a shape refused above is not one.
                        let selects_all = selectors
                            .iter()
                            .any(|s| s.match_labels.is_empty() && s.expressions.is_empty());
                        // `interfaces` narrows an L2 announcement to named interfaces,
                        // which a node may lack: coverage is then not evaluated.
                        let mut restricted = false;
                        for k in ["nodeSelectors", "peers", "interfaces"] {
                            if k == "interfaces" && kind != "L2Advertisement" {
                                continue;
                            }
                            restricted |= list_len(k)? > 0;
                        }
                        // A prefix length of the family: MetalLB refuses one past it.
                        let length = |key: &str, max: u64| -> eyre::Result<Option<u8>> {
                            match obj.spec.get(key) {
                                None | Some(serde_yaml::Value::Null) => Ok(None),
                                Some(v) => v
                                    .as_u64()
                                    .filter(|n| *n <= max)
                                    .and_then(|n| u8::try_from(n).ok())
                                    .map(Some)
                                    .ok_or_else(|| {
                                        eyre::eyre!(
                                            "{}: {kind} {} {key} is not a prefix length (0 to {max})",
                                            path.display(),
                                            obj.metadata.name
                                        )
                                    }),
                            }
                        };
                        let aggregation_length = length("aggregationLength", 32)?;
                        let aggregation_length_v6 = length("aggregationLengthV6", 128)?;
                        list.push(Advertisement {
                            name: obj.metadata.name,
                            pools: pools.filter(|p| !p.is_empty()),
                            has_selectors,
                            selects_all,
                            selectors,
                            unevaluable,
                            restricted,
                            aggregation_length,
                            aggregation_length_v6,
                        });
                    }
                    _ => {}
                }
            }
        }
    }
    // MetalLB refuses a BGPAdvertisement whose aggregation length is shorter than the
    // prefix of a pool it selects (the default, 32 or 128, never is).
    for a in &cfg.advertisements {
        let selects = |p: &&Pool| {
            a.selects_all
                || a.selects_by_label(p)
                || match &a.pools {
                    Some(list) => list.contains(&p.name),
                    None => !a.has_selectors,
                }
        };
        for p in cfg.pools.iter().filter(selects) {
            // A range is summarised into CIDRs as MetalLB does; its widest one counts.
            for e in &p.addresses {
                let (v4, shortest, text) = match e {
                    // MetalLB takes an IPv4-mapped CIDR as IPv4, its mask as written: a
                    // `/120` is held to the IPv4 length and refused.
                    Addresses::Net(net) => (
                        net.addr().to_canonical().is_ipv4(),
                        net.prefix_len(),
                        net.to_string(),
                    ),
                    Addresses::Range(IpAddr::V4(a), IpAddr::V4(b)) => (
                        true,
                        shortest_prefix(u128::from(u32::from(*a)), u128::from(u32::from(*b)), 32),
                        format!("{a}-{b}"),
                    ),
                    Addresses::Range(IpAddr::V6(a), IpAddr::V6(b)) => (
                        false,
                        shortest_prefix(u128::from(*a), u128::from(*b), 128),
                        format!("{a}-{b}"),
                    ),
                    Addresses::Range(..) => continue,
                };
                let (length, key, default) = if v4 {
                    (a.aggregation_length, "aggregationLength", 32)
                } else {
                    (a.aggregation_length_v6, "aggregationLengthV6", 128)
                };
                let length = length.unwrap_or(default);
                eyre::ensure!(
                    length >= shortest,
                    "{}: BGPAdvertisement {} {key} {length} is shorter than IPAddressPool {} {text} (its widest CIDR is a /{shortest}), which MetalLB refuses",
                    cfg.path.display(),
                    a.name,
                    p.name
                );
            }
        }
    }
    Ok(Some(cfg))
}

/// Why an `ipAddressPoolSelectors` entry could not be read as a label selector.
enum SelectorFault {
    /// A shape this tool does not read: which pools it reaches is unknown.
    Unreadable,
    /// A selector Kubernetes refuses (`In` without values, `Exists` with values).
    Invalid(String),
}

/// One `ipAddressPoolSelectors` entry read as a label selector.
fn pool_selector(sel: &serde_yaml::Value) -> Result<PoolSelector, SelectorFault> {
    let unreadable = || SelectorFault::Unreadable;
    let m = sel.as_mapping().ok_or_else(unreadable)?;
    let mut match_labels = std::collections::BTreeMap::new();
    match m.get("matchLabels") {
        None | Some(serde_yaml::Value::Null) => {}
        Some(serde_yaml::Value::Mapping(labels)) => {
            for (k, v) in labels {
                match_labels.insert(
                    k.as_str().ok_or_else(unreadable)?.to_string(),
                    v.as_str().ok_or_else(unreadable)?.to_string(),
                );
            }
        }
        // Kubernetes refuses a `matchLabels` that is no mapping (`[]` included).
        Some(_) => {
            return Err(SelectorFault::Invalid(
                "matchLabels is not a mapping of label to value".to_string(),
            ));
        }
    }
    let mut expressions = Vec::new();
    match m.get("matchExpressions") {
        None | Some(serde_yaml::Value::Null) => {}
        Some(serde_yaml::Value::Sequence(list)) => {
            for e in list {
                let key = e
                    .get("key")
                    .and_then(serde_yaml::Value::as_str)
                    .ok_or_else(unreadable)?
                    .to_string();
                let op = e
                    .get("operator")
                    .and_then(serde_yaml::Value::as_str)
                    .ok_or_else(unreadable)?;
                let operator = match op {
                    "In" => LabelOperator::In,
                    "NotIn" => LabelOperator::NotIn,
                    "Exists" => LabelOperator::Exists,
                    "DoesNotExist" => LabelOperator::DoesNotExist,
                    other => {
                        return Err(SelectorFault::Invalid(format!(
                            "matchExpressions {key} has operator {other}, not In, NotIn, Exists or DoesNotExist"
                        )));
                    }
                };
                let mut values: Vec<String> = match e.get("values") {
                    None | Some(serde_yaml::Value::Null) => Vec::new(),
                    Some(serde_yaml::Value::Sequence(vs)) => vs
                        .iter()
                        .map(|v| v.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(unreadable)?,
                    Some(_) => return Err(unreadable()),
                };
                // The values are a set: `[a, b]` and `[b, a]` are one requirement, so two
                // selectors spelling it differently compare equal; MetalLB refuses a value
                // listed twice in one expression.
                values.sort_unstable();
                if values.windows(2).any(|w| w[0] == w[1]) {
                    return Err(SelectorFault::Invalid(format!(
                        "matchExpressions {key} {op} lists a value twice"
                    )));
                }
                // Kubernetes refuses `In`/`NotIn` without values and `Exists`/`DoesNotExist`
                // with them.
                let needs_values = matches!(operator, LabelOperator::In | LabelOperator::NotIn);
                if needs_values && values.is_empty() {
                    return Err(SelectorFault::Invalid(format!(
                        "matchExpressions {key} {op} has no values"
                    )));
                }
                if !needs_values && !values.is_empty() {
                    return Err(SelectorFault::Invalid(format!(
                        "matchExpressions {key} {op} takes no values"
                    )));
                }
                let expression = LabelExpression {
                    key,
                    operator,
                    values,
                };
                // MetalLB refuses the same requirement twice in one selector.
                if expressions.contains(&expression) {
                    return Err(SelectorFault::Invalid(format!(
                        "matchExpressions {} {op} is listed twice",
                        expression.key
                    )));
                }
                expressions.push(expression);
            }
        }
        Some(_) => {
            return Err(SelectorFault::Invalid(
                "matchExpressions is not a list".to_string(),
            ));
        }
    }
    Ok(PoolSelector {
        match_labels,
        expressions,
    })
}

/// The shortest prefix length among the CIDRs that cover `start..=end` exactly, as MetalLB
/// summarises a range (`bits` is 32 or 128).
fn shortest_prefix(mut start: u128, end: u128, bits: u32) -> u8 {
    let mut shortest = bits;
    while start <= end {
        // The largest aligned block at `start` that stays within the range.
        let mut size_bits = 0u32;
        while size_bits + 1 < bits {
            let size = 1u128 << (size_bits + 1);
            if !start.is_multiple_of(size) || size - 1 > end - start {
                break;
            }
            size_bits += 1;
        }
        shortest = shortest.min(bits - size_bits);
        match start.checked_add(1u128 << size_bits) {
            Some(next) => start = next,
            None => break,
        }
    }
    shortest as u8
}

/// Whether a kustomize resource is marked `config.kubernetes.io/local-config`, kept out
/// of the rendered output.
fn is_local_config(value: &serde_yaml::Value) -> bool {
    // kustomize keeps the resource only when the annotation is absent or exactly `false`.
    match value
        .get("metadata")
        .and_then(|m| m.get("annotations"))
        .and_then(|a| a.get("config.kubernetes.io/local-config"))
    {
        None | Some(serde_yaml::Value::Null) => false,
        Some(serde_yaml::Value::Bool(b)) => *b,
        Some(v) => v.as_str() != Some("false"),
    }
}

/// The resources of `value`: itself, or the items of a `kind: List`, Lists inside it
/// flattened as `kubectl apply` flattens them.
fn flatten_lists(value: serde_yaml::Value, out: &mut Vec<serde_yaml::Value>) {
    if value.get("kind").and_then(serde_yaml::Value::as_str) == Some("List") {
        for item in value
            .get("items")
            .and_then(serde_yaml::Value::as_sequence)
            .cloned()
            .unwrap_or_default()
        {
            flatten_lists(item, out);
        }
    } else {
        out.push(value);
    }
}

/// The manifest files a `metallbConfig` names: the file itself, or the plain `resources`
/// of a kustomize directory, which `setup.sh --metallb-config` accepts too. A kustomization
/// that transforms its resources (patches, generators, name prefixes) has to be rendered
/// first (`kubectl kustomize <dir> > <file>`) and the output named instead.
fn metallb_files(path: &Path) -> eyre::Result<Vec<PathBuf>> {
    if !path.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    // kustomize refuses a directory with more than one of the recognised names.
    let found: Vec<PathBuf> = ["kustomization.yaml", "kustomization.yml", "Kustomization"]
        .iter()
        .map(|f| path.join(f))
        .filter(|p| p.is_file())
        .collect();
    let kustomization = match found.as_slice() {
        [one] => one.clone(),
        [] => {
            eyre::bail!(
                "{}: a directory without a kustomization file",
                path.display()
            );
        }
        many => {
            eyre::bail!(
                "{}: more than one kustomization file ({}), which kustomize refuses",
                path.display(),
                many.iter()
                    .filter_map(|p| p.file_name())
                    .map(|n| n.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    };
    let k: serde_yaml::Mapping = serde_yaml::from_value(read_yaml(&kustomization)?)
        .wrap_err_with(|| format!("parsing {}", kustomization.display()))?;
    let mut files = Vec::new();
    for (key, value) in &k {
        match key.as_str().unwrap_or_default() {
            "resources" => {
                // kustomize takes a list; a scalar is a mistake it refuses.
                let Some(list) = value.as_sequence() else {
                    eyre::bail!("{}: `resources` is not a list", kustomization.display());
                };
                for r in list {
                    let Some(r) = r.as_str() else {
                        eyre::bail!(
                            "{}: a resource entry is not a string",
                            kustomization.display()
                        );
                    };
                    let file = path.join(r);
                    // kubectl's default load restrictor refuses a resource outside the
                    // kustomization directory, so the apply would fail where this passes.
                    let inside = match (file.canonicalize(), path.canonicalize()) {
                        (Ok(f), Ok(d)) => f.starts_with(d),
                        _ => false,
                    };
                    if r.contains("://") || !file.is_file() || !inside {
                        eyre::bail!(
                            "{}: resource {r} is not a file in the directory; render the kustomization with `kubectl kustomize` and name the output",
                            kustomization.display()
                        );
                    }
                    files.push(file);
                }
            }
            // Keys that change nothing in what the resources say about pools, peers and
            // advertisements: generator settings without generators, and build annotations.
            "apiVersion" | "kind" | "metadata" | "generatorOptions" | "buildMetadata" => {}
            // Label transforms change which pools an advertisement's selectors reach.
            "commonLabels" | "labels" => {
                eyre::bail!(
                    "{}: `{}` relabels every resource, which decides what the pool selectors reach; render the kustomization with `kubectl kustomize` and name the output",
                    kustomization.display(),
                    key.as_str().unwrap_or_default()
                );
            }
            // Annotations kustomize adds before it drops local-config resources: one
            // setting that marker decides what is rendered.
            "commonAnnotations" => {
                if value
                    .as_mapping()
                    .is_some_and(|m| m.contains_key("config.kubernetes.io/local-config"))
                {
                    eyre::bail!(
                        "{}: `commonAnnotations` sets config.kubernetes.io/local-config, which decides what is rendered; render the kustomization with `kubectl kustomize` and name the output",
                        kustomization.display()
                    );
                }
            }
            // `namespace` moves every resource, so the pools and peers land where the raw
            // files do not say.
            "namespace" => {
                eyre::bail!(
                    "{}: `namespace` renames every resource's namespace; render the kustomization with `kubectl kustomize` and name the output",
                    kustomization.display()
                );
            }
            other => {
                eyre::bail!(
                    "{}: `{other}` cannot be read directly; render the kustomization with `kubectl kustomize` and name the output",
                    kustomization.display()
                );
            }
        }
    }
    Ok(files)
}

#[cfg(test)]
mod selector_tests {
    use super::*;

    /// An IPv4 pin lies in an IPv4-mapped CIDR as MetalLB reads it; native IPv6 membership
    /// is unchanged.
    #[test]
    fn an_ipv4_pin_matches_an_ipv4_mapped_cidr() {
        let mapped = Addresses::parse("::ffff:192.0.2.0/120").unwrap();
        assert!(mapped.contains("192.0.2.10".parse().unwrap()));
        assert!(!mapped.contains("192.0.3.10".parse().unwrap()));
        let native = Addresses::parse("2001:db8::/64").unwrap();
        assert!(native.contains("2001:db8::10".parse().unwrap()));
        assert!(!native.contains("192.0.2.10".parse().unwrap()));
    }

    /// A selector that is no object is reported, not read as the open selector.
    #[test]
    fn a_scalar_selector_is_reported() {
        let mut unsupported = Vec::new();
        let hosts =
            selector_hostnames(&[serde_yaml::Value::String("sc1".into())], &mut unsupported);
        assert!(hosts.is_empty());
        assert_eq!(unsupported, vec!["selector 0 is not a mapping".to_string()]);
    }
}

/// The hostnames a MetalLB `nodeSelectors` list can select: within one selector every
/// requirement must hold (so `matchLabels` and `matchExpressions` on the hostname are
/// intersected), and the selectors are alternatives (their results are united). Any label or
/// operator other than `kubernetes.io/hostname` `In` is recorded in `unsupported` for the
/// check to report, as is a selector whose requirements exclude every node.
fn selector_hostnames(
    selectors: &[serde_yaml::Value],
    unsupported: &mut Vec<String>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // A selector with no requirement matches every node; the list then selects every node
    // whatever the others say, which the empty result expresses.
    let mut unrestricted = false;
    for (i, sel) in selectors.iter().enumerate() {
        // Each requirement is a set of hostnames; the selector matches their intersection.
        let mut requirements: Vec<Vec<String>> = Vec::new();
        // A field in the wrong shape is reported, not read as "no requirement"; so is a
        // selector that is no object at all (the API requires one; `{}` is the open one).
        if !sel.is_mapping() {
            unsupported.push(format!("selector {i} is not a mapping"));
            continue;
        }
        if sel.get("matchLabels").is_some_and(|l| !l.is_mapping()) {
            unsupported.push(format!("selector {i} matchLabels is not a mapping"));
            continue;
        }
        if sel
            .get("matchExpressions")
            .is_some_and(|e| !e.is_sequence())
        {
            unsupported.push(format!("selector {i} matchExpressions is not a list"));
            continue;
        }
        if let Some(labels) = sel
            .get("matchLabels")
            .and_then(serde_yaml::Value::as_mapping)
        {
            for (k, v) in labels {
                match (k.as_str(), v.as_str()) {
                    (Some("kubernetes.io/hostname"), Some(h)) => {
                        requirements.push(vec![h.to_string()])
                    }
                    (Some(k), _) => unsupported.push(format!("matchLabels {k}")),
                    _ => {}
                }
            }
        }
        for e in sel
            .get("matchExpressions")
            .and_then(serde_yaml::Value::as_sequence)
            .into_iter()
            .flatten()
        {
            let key = e
                .get("key")
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or("?");
            // Kubernetes requires the operator; an expression without one is invalid.
            let Some(op) = e.get("operator").and_then(serde_yaml::Value::as_str) else {
                unsupported.push(format!("matchExpressions {key} without operator"));
                continue;
            };
            if key != "kubernetes.io/hostname" || op != "In" {
                unsupported.push(format!("matchExpressions {key} {op}"));
                continue;
            }
            requirements.push(
                e.get("values")
                    .and_then(serde_yaml::Value::as_sequence)
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
            );
        }
        let Some(first) = requirements.first() else {
            // No requirement at all (an empty selector, or empty matchLabels and
            // matchExpressions) matches every node; a selector whose only terms were
            // unsupported stays unknown.
            let labels_n = sel
                .get("matchLabels")
                .and_then(serde_yaml::Value::as_mapping)
                .map_or(0, |m| m.len());
            let exprs_n = sel
                .get("matchExpressions")
                .and_then(serde_yaml::Value::as_sequence)
                .map_or(0, |v| v.len());
            if labels_n == 0 && exprs_n == 0 {
                unrestricted = true;
            }
            continue;
        };
        let selected: Vec<String> = first
            .iter()
            .filter(|h| requirements.iter().all(|r| r.contains(h)))
            .cloned()
            .collect();
        if selected.is_empty() {
            unsupported.push(format!("nodeSelectors[{i}] selects no node"));
        }
        for h in selected {
            if !out.contains(&h) {
                out.push(h);
            }
        }
    }
    if unrestricted { Vec::new() } else { out }
}

fn read_yaml(path: &Path) -> eyre::Result<serde_yaml::Value> {
    let text =
        std::fs::read_to_string(path).wrap_err_with(|| format!("reading {}", path.display()))?;
    parse_yaml(path, &text)
}

/// The text of a collateral as a YAML tree, named by its path in the diagnostics.
pub(crate) fn parse_yaml(path: &Path, text: &str) -> eyre::Result<serde_yaml::Value> {
    // A placeholder file passes `config.collaterals.present`; read as an empty tree it would
    // fail every rule about its keys, so it is named here instead.
    eyre::ensure!(
        !text.trim().is_empty(),
        "{} is empty; write the values file before this check",
        path.display()
    );
    let mut value: serde_yaml::Value =
        serde_yaml::from_str(text).wrap_err_with(|| format!("parsing {}", path.display()))?;
    // Helm resolves `<<: *anchor` merge keys; resolved here too, so a key a merge supplies
    // is read at its path.
    value
        .apply_merge()
        .wrap_err_with(|| format!("parsing {} (merge keys)", path.display()))?;
    Ok(value)
}

/// A NICo TOML parsed, with a failure that names the place and the parser's message only:
/// the source line is not echoed, since a malformed value (a `database_url` with a
/// password) would otherwise reach the report.
pub(crate) fn parse_toml(path: &Path, which: &str, text: &str) -> eyre::Result<toml::Table> {
    text.parse::<toml::Table>().map_err(|e| {
        let at = e
            .span()
            .map(|s| {
                let (line, col) = line_col(text, s.start);
                format!(" at line {line}, column {col}")
            })
            .unwrap_or_default();
        eyre::eyre!(
            "{}: the {which}NICo TOML does not parse{at}: {}",
            path.display(),
            e.message()
        )
    })
}

/// One-based line and column of byte offset `at` in `text`.
fn line_col(text: &str, at: usize) -> (usize, usize) {
    let before = &text[..at.min(text.len())];
    let line = before.matches('\n').count() + 1;
    let col = before.rsplit('\n').next().map_or(0, str::len) + 1;
    (line, col)
}

/// A string at a dotted path in a TOML table (`dpf.services.dpu_agent.helm_repo_url`).
pub(crate) fn toml_str<'a>(table: &'a toml::Table, path: &str) -> Option<&'a str> {
    let mut keys = path.split('.');
    let mut v: &toml::Value = table.get(keys.next()?)?;
    for key in keys {
        v = v.get(key)?;
    }
    v.as_str()
}

/// A values file read as a tree, with dotted-path access.
pub(crate) struct Values {
    pub(crate) path: PathBuf,
    pub(crate) root: serde_yaml::Value,
}

impl Values {
    pub(crate) fn get(&self, path: &str) -> Option<&serde_yaml::Value> {
        yaml_get(&self.root, path)
    }

    pub(crate) fn str(&self, path: &str) -> Option<&str> {
        self.get(path).and_then(serde_yaml::Value::as_str)
    }

    pub(crate) fn u64(&self, path: &str) -> Option<u64> {
        self.get(path).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
    }

    pub(crate) fn bool(&self, path: &str) -> Option<bool> {
        self.get(path).and_then(serde_yaml::Value::as_bool)
    }

    /// The file name, for observed text.
    pub(crate) fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }
}

/// The value at a dotted path (`postgresql.resources.limits.memory`); a `[n]` suffix
/// indexes a sequence (`localData[2].addresses`).
pub(crate) fn yaml_get<'a>(
    root: &'a serde_yaml::Value,
    path: &str,
) -> Option<&'a serde_yaml::Value> {
    let mut v = root;
    for part in path.split('.') {
        let (key, index) = match part.split_once('[') {
            Some((k, rest)) => (
                k,
                rest.strip_suffix(']').and_then(|i| i.parse::<usize>().ok()),
            ),
            None => (part, None),
        };
        if !key.is_empty() {
            v = v.get(key)?;
        }
        if let Some(i) = index {
            v = v.get(i)?;
        }
    }
    Some(v)
}

pub(crate) fn helm_prereqs_values(ctx: &Ctx) -> eyre::Result<Values> {
    values(ctx, &ctx.sd.collaterals.helm_prereqs_values)
}

pub(crate) fn rest_values(ctx: &Ctx) -> eyre::Result<Values> {
    values(ctx, &ctx.sd.collaterals.rest_values)
}

pub(crate) fn site_agent_values(ctx: &Ctx) -> eyre::Result<Values> {
    values(ctx, &ctx.sd.collaterals.site_agent_values)
}

/// The Core values as a tree, for the keys beside the TOML.
pub(crate) fn core_values_tree(ctx: &Ctx) -> eyre::Result<Values> {
    values(ctx, &ctx.sd.collaterals.core_values)
}

fn values(ctx: &Ctx, rel: &Path) -> eyre::Result<Values> {
    let path = ctx.resolve(rel);
    let root = read_yaml(&path)?;
    Ok(Values { path, root })
}

/// The control-plane DPU site yaml, in the schema `build-dpu-install-iso.sh` accepts: the
/// builder's known keys and nothing else. Every field is optional here so that a missing
/// required field is the rules check's row, not a parse error.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct CpDpuSite {
    pub(crate) datacenter_asn: Option<u32>,
    pub(crate) site_controller_routes_asn: Option<u32>,
    pub(crate) bgp_asn_start: Option<u32>,
    pub(crate) site_controller_mtu_size: Option<u32>,
    pub(crate) name_server: Option<IpAddr>,
    pub(crate) ubuntu_password_hash: Option<String>,
    pub(crate) forge_dpu_loopback_prefix: Option<IpNet>,
    pub(crate) forge_service_vip_prefix: Option<IpNet>,
    pub(crate) forge_control_plane_prefix: Option<IpNet>,
    pub(crate) install_with_leaf_password: Option<serde_yaml::Value>,
    pub(crate) fnn: Option<CpDpuFnn>,
    #[serde(default)]
    pub(crate) site_controller_nodes: Vec<CpDpuNode>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct CpDpuFnn {
    pub(crate) control_plane_vni: Option<u64>,
    pub(crate) vpc_vrf_loopback_prefix: Option<IpNet>,
    pub(crate) common_managed_node_bmc_route_target: Option<u64>,
    pub(crate) common_site_controller_route_target: Option<u64>,
    pub(crate) common_admin_network_target: Option<u64>,
    /// Kept raw: the builder requires a map keyed `<asn>:<n>`, and a sequence is the
    /// mistake it guards against.
    pub(crate) route_targets_to_import: Option<serde_yaml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct CpDpuNode {
    pub(crate) host_name: Option<String>,
    pub(crate) mac: Option<String>,
    pub(crate) node_id: Option<u32>,
}

pub(crate) struct CpDpuSiteFile {
    pub(crate) path: PathBuf,
    pub(crate) site: CpDpuSite,
}

/// The CP-DPU site yaml when the site controllers carry a DPU: a plain-NIC site builds no
/// ISO, so a stale or broken yaml it still names stops no check that is not about it
/// (`config.collaterals.present` warns about the file, `config.cp-dpu-yaml.rules` skips).
pub(crate) fn cp_dpu_site_yaml_if_dpu(ctx: &Ctx) -> eyre::Result<Option<CpDpuSiteFile>> {
    if ctx.decided("dpu-in-the-site-controllers", "no DPU") {
        return Ok(None);
    }
    cp_dpu_site_yaml(ctx)
}

/// `None` when the site definition names no CP-DPU site yaml.
pub(crate) fn cp_dpu_site_yaml(ctx: &Ctx) -> eyre::Result<Option<CpDpuSiteFile>> {
    let Some(rel) = &ctx.sd.collaterals.cp_dpu_site_yaml else {
        return Ok(None);
    };
    let path = ctx.resolve(rel);
    let text =
        std::fs::read_to_string(&path).wrap_err_with(|| format!("reading {}", path.display()))?;
    let site = serde_yaml::from_str(&text)
        .wrap_err_with(|| format!("{}: not a control-plane DPU site yaml", path.display()))?;
    Ok(Some(CpDpuSiteFile { path, site }))
}

#[cfg(test)]
mod toml_path_tests {
    use super::toml_str;

    /// A reversed or mixed-family range is refused as MetalLB refuses it; equal ends are
    /// one address.
    #[test]
    fn a_reversed_pool_range_is_refused() {
        assert!(super::Addresses::parse("10.10.126.206-10.10.126.205").is_err());
        assert!(super::Addresses::parse("192.0.2.0/24 ").is_err());
        // An IPv4-mapped end is IPv4 to MetalLB: one family, not mixed.
        assert!(super::Addresses::parse("192.0.2.10-::ffff:192.0.2.11").is_ok());
        assert!(super::Addresses::parse("192.0.2.0/24").is_ok());
        assert!(super::Addresses::parse("10.10.126.205-fd00::1").is_err());
        assert!(super::Addresses::parse("10.10.126.205-10.10.126.205").is_ok());
        assert!(super::Addresses::parse("10.10.126.200-10.10.126.205").is_ok());
    }

    /// `avoidBuggyIPs` keeps .0 and .255 inside the span but out of allocation.
    #[test]
    fn a_pool_avoiding_buggy_ips_withholds_dot_zero_and_dot_255() {
        let pool = super::Pool {
            name: "p".to_string(),
            labels: Default::default(),
            addresses: vec![super::Addresses::parse("10.10.126.0/24").unwrap()],
            auto_assign: true,
            avoid_buggy_ips: true,
            service_allocation: false,
        };
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        assert!(pool.contains(ip("10.10.126.255")));
        assert!(!pool.hands_out(ip("10.10.126.255")));
        assert!(!pool.hands_out(ip("10.10.126.0")));
        assert!(pool.hands_out(ip("10.10.126.1")));
        let plain = super::Pool {
            avoid_buggy_ips: false,
            service_allocation: false,
            ..pool
        };
        assert!(plain.hands_out(ip("10.10.126.255")));
    }

    #[test]
    fn a_top_level_key_is_read_like_a_dotted_path() {
        let t: toml::Table = toml::from_str("sitename = \"s1\"\n[dpf]\nmode = \"x\"\n").unwrap();
        assert_eq!(toml_str(&t, "sitename"), Some("s1"));
        assert_eq!(toml_str(&t, "dpf.mode"), Some("x"));
        assert_eq!(toml_str(&t, "dpf"), None);
    }
}

#[cfg(test)]
mod vip_tests {
    use super::collect_vips;

    #[test]
    fn an_empty_entry_in_a_list_is_invalid_while_an_empty_value_is_unset() {
        let read = |text: &str| {
            let v: serde_yaml::Value = serde_yaml::from_str(&format!(
                "svc:\n  ipFamilyPolicy: RequireDualStack\n  ipFamilies: [IPv4, IPv6]\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: \"{text}\"\n"
            ))
            .unwrap();
            let (mut out, mut bad) = (Vec::new(), Vec::new());
            collect_vips(&v, String::new(), &mut out, &mut bad, &mut Vec::new(), None);
            (out.len(), bad)
        };
        // One address per family: a dual-stack request passes, two of one family do not.
        assert_eq!(read("10.0.0.1,2001:db8::1"), (2, vec![]));
        let (n, bad) = read("10.0.0.1,10.0.0.2");
        assert_eq!(n, 0);
        assert_eq!(
            bad,
            vec![
                "svc (`10.0.0.1,10.0.0.2` asks for two addresses of one family; one per family at most)"
                    .to_string()
            ]
        );
        // MetalLB 0.14.5 reads the `metallb.universe.tf` spelling only.
        let both: serde_yaml::Value = serde_yaml::from_str(
            "svc:\n  annotations:\n    metallb.io/loadBalancerIPs: 10.0.0.1\n    metallb.universe.tf/loadBalancerIPs: nonsense\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &both,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(
            (out.len(), bad),
            (0, vec!["svc `nonsense`".to_string()]),
            "the legacy spelling is the one the installed MetalLB reads"
        );
        let new_only: serde_yaml::Value = serde_yaml::from_str(
            "svc:\n  annotations:\n    metallb.io/loadBalancerIPs: 10.0.0.1\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &new_only,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(out.len(), 0);
        assert_eq!(
            bad,
            vec![
                "svc (metallb.io/loadBalancerIPs is not read by MetalLB 0.14.5; spell it metallb.universe.tf/loadBalancerIPs)"
                    .to_string()
            ]
        );
        // `RequireDualStack` with one listed family, or none, is a dual-stack Service: the
        // cluster adds the other family, so a pin must hold one address of each.
        for svc in [
            "svc:\n  ipFamilyPolicy: RequireDualStack\n  ipFamilies: [IPv4]\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: 10.0.0.195\n",
            "svc:\n  ipFamilyPolicy: RequireDualStack\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: 10.0.0.195\n",
        ] {
            let v: serde_yaml::Value = serde_yaml::from_str(svc).unwrap();
            let (mut out, mut bad) = (Vec::new(), Vec::new());
            collect_vips(&v, String::new(), &mut out, &mut bad, &mut Vec::new(), None);
            assert_eq!(
                bad,
                vec![
                    "svc (`10.0.0.195` pins one family while the Service is dual-stack; pin one address of each family)".to_string()
                ],
                "{svc}"
            );
        }
        // `PreferDualStack` with one listed family takes a pin of that family, alone or
        // with one of the other, compared as written: which count the cluster assigns is
        // noted as not verified. A pin of the other family alone is refused on any cluster.
        for (pins, assigned_on) in [
            ("10.0.0.195", "single-stack"),
            ("10.0.0.195,2001:db8::10", "dual-stack"),
        ] {
            let v: serde_yaml::Value = serde_yaml::from_str(&format!(
                "svc:\n  ipFamilyPolicy: PreferDualStack\n  ipFamilies: [IPv4]\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: {pins}\n"
            ))
            .unwrap();
            let (mut out, mut bad, mut notes) = (Vec::new(), Vec::new(), Vec::new());
            collect_vips(&v, String::new(), &mut out, &mut bad, &mut notes, None);
            assert!(
                bad.is_empty() && out.len() == pins.split(',').count(),
                "{pins}: {bad:?}"
            );
            assert_eq!(notes.len(), 1, "{pins}: {notes:?}");
            assert!(
                notes[0].contains(&format!("assigns it on a {assigned_on} cluster")),
                "{pins}: {notes:?}"
            );
        }
        // Two listed families with no policy are a `SingleStack` Service to Kubernetes,
        // which refuses two families under it: the Service is not created, whatever the
        // pin; written `SingleStack` (unbound's chart default) the same.
        let defaulted: serde_yaml::Value = serde_yaml::from_str(
            "svc:\n  ipFamilies: [IPv4, IPv6]\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: 10.0.0.195,2001:db8::10\n",
        )
        .unwrap();
        let (mut out, mut bad, mut notes) = (Vec::new(), Vec::new(), Vec::new());
        collect_vips(
            &defaulted,
            String::new(),
            &mut out,
            &mut bad,
            &mut notes,
            None,
        );
        assert_eq!(
            bad,
            vec![
                "svc (ipFamilies lists two families under ipFamilyPolicy SingleStack, the default when the chart renders none, which Kubernetes refuses; the Service is not created)".to_string()
            ]
        );
        assert!(out.is_empty());
        let unbound: serde_yaml::Value = serde_yaml::from_str(
            "unbound:\n  enabled: true\n  externalService:\n    enabled: true\n    ipFamilyPolicy: SingleStack\n    ipFamilies: [IPv4, IPv6]\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.0.0.195,2001:db8::10\n",
        )
        .unwrap();
        let (mut out, mut bad, mut notes) = (Vec::new(), Vec::new(), Vec::new());
        collect_vips(
            &unbound,
            String::new(),
            &mut out,
            &mut bad,
            &mut notes,
            None,
        );
        assert_eq!(
            bad,
            vec![
                "unbound.externalService (ipFamilies lists two families under ipFamilyPolicy SingleStack, which Kubernetes refuses; the Service is not created)".to_string()
            ]
        );
        assert!(out.is_empty() && notes.is_empty());
        let v6_only: serde_yaml::Value = serde_yaml::from_str(
            "svc:\n  ipFamilyPolicy: PreferDualStack\n  ipFamilies: [IPv4]\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: 2001:db8::10\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &v6_only,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(
            bad,
            vec![
                "svc (`2001:db8::10` has no IPv4 address while the Service lists IPv4 as its family; pin one of that family, an IPv6 address beside it at most)".to_string()
            ]
        );
        assert!(out.is_empty());
        // An address of a family the Service does not render is refused by MetalLB: IPv6
        // on an IPv4 single-stack Service, IPv4 on the DHCPv6 relay; `ipFamilies` widens it.
        let wrong: serde_yaml::Value = serde_yaml::from_str(
            "nico-dhcp:\n  externalService:\n    enabled: true\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: fd00::194\n  v6ExternalService:\n    enabled: true\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.0.0.194\n  dualStack:\n    ipFamilyPolicy: RequireDualStack\n    ipFamilies: [IPv4, IPv6]\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.0.0.195,fd00::195\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &wrong,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(
            bad,
            vec![
                "nico-dhcp.externalService (fd00::194 is IPv6 while the Service renders IPv4 only; pin an address of that family; the chart fixes the Service's family)".to_string(),
                "nico-dhcp.v6ExternalService (10.0.0.194 is IPv4 while the Service renders IPv6 only; pin an address of that family; the chart fixes the Service's family)".to_string(),
            ]
        );
        // nico-dhcp's external Service is rendered IPv4 single-stack whatever its values say.
        let dhcp: serde_yaml::Value = serde_yaml::from_str(
            "nico-dhcp:\n  externalService:\n    enabled: true\n    ipFamilyPolicy: RequireDualStack\n    ipFamilies: [IPv4, IPv6]\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.0.0.194,fd00::194\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &dhcp,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(out.len(), 0, "{out:?}");
        assert!(
            bad.iter()
                .any(|b| b.contains("fd00::194 is IPv6 while the Service renders IPv4 only")),
            "{bad:?}"
        );
        // Two families listed with no policy: the chart renders them as listed and no
        // policy, which Kubernetes defaults to `SingleStack` and then refuses; the Service
        // is not created, so its pin counts for nothing.
        let no_policy: serde_yaml::Value = serde_yaml::from_str(
            "nico-api:\n  externalService:\n    enabled: true\n    ipFamilies: [IPv4, IPv6]\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 192.0.2.10,2001:db8::10\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &no_policy,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert!(out.is_empty(), "{out:?}");
        assert!(
            bad.iter().any(|b| b.contains(
                "two families under ipFamilyPolicy SingleStack, the default when the chart renders none"
            )),
            "{bad:?}"
        );
        // nico-dns renders one Service per replica: a per-pod entry beyond `replicas`
        // pins nothing.
        let beyond: serde_yaml::Value = serde_yaml::from_str(
            "nico-dns:\n  replicas: \"1\"\n  externalService:\n    enabled: true\n    perPodAnnotations:\n      - metallb.universe.tf/loadBalancerIPs: 10.0.0.1\n      - metallb.universe.tf/loadBalancerIPs: 10.0.0.2\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &beyond,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(bad.is_empty(), "{bad:?}");
        // The relay renders IPv6 whatever `ipFamilies` above it says.
        let relay: serde_yaml::Value = serde_yaml::from_str(
            "nico-dhcp:\n  ipFamilies: [IPv4]\n  v6ExternalService:\n    enabled: true\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.0.0.194\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &relay,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert!(out.is_empty());
        assert!(
            bad.iter()
                .any(|b| b.contains("10.0.0.194 is IPv4 while the Service renders IPv6 only")),
            "{bad:?}"
        );
        // An exactly empty annotation on a dual-stack Service is no request, not a pin
        // missing a family.
        let empty_dual: serde_yaml::Value = serde_yaml::from_str(
            "svc:\n  ipFamilyPolicy: RequireDualStack\n  ipFamilies: [IPv4, IPv6]\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: \"\"\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &empty_dual,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert!(out.is_empty() && bad.is_empty(), "{out:?} {bad:?}");
        // A dual-stack Service takes one address of each family.
        let dual: serde_yaml::Value = serde_yaml::from_str(
            "svc:\n  ipFamilyPolicy: RequireDualStack\n  ipFamilies: [IPv4, IPv6]\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: 10.0.0.195\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &dual,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(out.len(), 0, "{out:?}");
        assert_eq!(
            bad,
            vec!["svc (`10.0.0.195` pins one family while the Service is dual-stack; pin one address of each family)".to_string()]
        );
        // An IPv4-mapped IPv6 address is IPv4 to MetalLB: two of one family, refused.
        let mapped: serde_yaml::Value = serde_yaml::from_str(
            "svc:\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: 192.0.2.10,::ffff:192.0.2.11\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &mapped,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(out.len(), 0, "{out:?}");
        assert!(
            bad.iter()
                .any(|b| b.contains("asks for two addresses of one family")),
            "{bad:?}"
        );
        // A request with an entry MetalLB cannot parse pins none of its addresses.
        let partly: serde_yaml::Value = serde_yaml::from_str(
            "svc:\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: 10.0.0.1,not-an-ip\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &partly,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(out.len(), 0, "{out:?}");
        assert_eq!(bad, vec!["svc `not-an-ip`".to_string()]);
        // The read spelling present but empty is no request either: MetalLB allocates
        // freely while the unread key names a VIP.
        let empty_read: serde_yaml::Value = serde_yaml::from_str(
            "svc:\n  annotations:\n    metallb.io/loadBalancerIPs: 10.0.0.1\n    metallb.universe.tf/loadBalancerIPs: \"\"\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &empty_read,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(out.len(), 0);
        assert_eq!(
            bad,
            vec![
                "svc (metallb.io/loadBalancerIPs is not read by MetalLB 0.14.5 and metallb.universe.tf/loadBalancerIPs is empty; set the VIP there)"
                    .to_string()
            ]
        );
        let off: serde_yaml::Value = serde_yaml::from_str(
            "svc:\n  externalService:\n    enabled: false\n    annotations:\n      metallb.io/loadBalancerIPs: nonsense\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &off,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(
            (out.len(), bad.len()),
            (0, 0),
            "a disabled Service is not rendered"
        );
        let omitted: serde_yaml::Value = serde_yaml::from_str(
            "svc:\n  externalService:\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.0.0.1\n      metallb.universe.tf/address-pool: p\n",
        )
        .unwrap();
        let (mut out, mut bad) = (Vec::new(), Vec::new());
        collect_vips(
            &omitted,
            String::new(),
            &mut out,
            &mut bad,
            &mut Vec::new(),
            None,
        );
        assert_eq!(
            (out.len(), bad.len()),
            (0, 0),
            "a Service block without `enabled: true` is not rendered: the charts default it to false"
        );
        let mut pools = Vec::new();
        super::collect_pool_requests(&omitted, String::new(), &mut pools);
        assert!(pools.is_empty(), "nor is its pool request read");
        assert_eq!(read(""), (0, vec![]));
        // Whitespace alone is a request to MetalLB, whose one entry trims to nothing.
        let (n, bad) = read(" ");
        assert_eq!(n, 0);
        assert_eq!(bad, vec!["svc (an empty entry in ` `)".to_string()]);
        let (n, bad) = read("10.0.0.1,");
        assert_eq!(n, 0);
        assert_eq!(bad, vec!["svc (an empty entry in `10.0.0.1,`)".to_string()]);
    }

    /// A top-level `enabled` is read by Helm for the umbrella chart's conditional subcharts
    /// only, with the chart's default where omitted; an unconditional chart deploys
    /// whatever it says.
    #[test]
    fn a_top_level_enabled_is_read_for_conditional_subcharts_only() {
        let pins = |text: &str| {
            let v: serde_yaml::Value = serde_yaml::from_str(text).unwrap();
            let (mut out, mut bad) = (Vec::new(), Vec::new());
            collect_vips(&v, String::new(), &mut out, &mut bad, &mut Vec::new(), None);
            assert!(bad.is_empty(), "{bad:?}");
            out.len()
        };
        let svc = "  externalService:\n    enabled: true\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.0.0.1\n";
        assert_eq!(
            pins(&format!("nico-dhcp:\n  enabled: false\n{svc}")),
            1,
            "nico-dhcp is not conditional"
        );
        assert_eq!(
            pins(&format!("unbound:\n{svc}")),
            0,
            "unbound defaults to off"
        );
        assert_eq!(pins(&format!("unbound:\n  enabled: true\n{svc}")), 1);
        assert_eq!(
            pins(&format!("nico-ntp:\n{svc}")),
            1,
            "nico-ntp defaults to on"
        );
        assert_eq!(pins(&format!("nico-ntp:\n  enabled: false\n{svc}")), 0);
    }

    /// A top-level `siteConfig` is the nico-api chart's own layout: the umbrella chart
    /// setup.sh installs never reads it, so the file is refused with the reason.
    #[test]
    fn a_top_level_site_config_is_refused_for_the_umbrella_chart() {
        let v: serde_yaml::Value = serde_yaml::from_str(
            "siteConfig:\n  nicoApiSiteConfig: |\n    [dpf]\n    enabled = true\n",
        )
        .unwrap();
        let err = super::core_toml_of(std::path::Path::new("nico-core.yaml"), &v).unwrap_err();
        assert!(
            format!("{err:#}").contains("siteConfig is at the top level"),
            "{err:#}"
        );
        let v: serde_yaml::Value = serde_yaml::from_str("nico-dhcp: {}\n").unwrap();
        let err = super::core_toml_of(std::path::Path::new("nico-core.yaml"), &v).unwrap_err();
        assert!(
            format!("{err:#}").contains("no TOML under nico-api.siteConfig.nicoApiSiteConfig"),
            "{err:#}"
        );
    }

    /// A TOML that does not parse is reported by place and message, never by its source
    /// line, which may hold a secret.
    #[test]
    fn a_toml_parse_error_does_not_echo_the_source_line() {
        let text = "sitename = \"s1\"\ndatabase_url = \"postgres://nico:hunter2@db/nico\n";
        let err = super::parse_toml(std::path::Path::new("nico-core.yaml"), "", text).unwrap_err();
        let shown = format!("{err:#}");
        assert!(
            shown.contains("the NICo TOML does not parse at line 2"),
            "{shown}"
        );
        assert!(!shown.contains("hunter2"), "{shown}");
    }

    /// A merge key (`<<: *anchor`) is resolved as Helm resolves it, so a value a merge
    /// supplies is read at its path.
    #[test]
    fn merge_keys_are_resolved() {
        let v = super::parse_yaml(
            std::path::Path::new("values.yaml"),
            "base: &b\n  enabled: true\nsvc:\n  <<: *b\n  name: s\n",
        )
        .unwrap();
        assert_eq!(v["svc"]["enabled"].as_bool(), Some(true));
        assert_eq!(v["svc"]["name"].as_str(), Some("s"));
    }

    /// An empty value is the charts' placeholder in either spelling; a Service of another
    /// type than LoadBalancer pins nothing, and its pool request is not read either.
    #[test]
    fn empty_values_and_non_load_balancer_services_pin_nothing() {
        let read = |text: &str| {
            let v: serde_yaml::Value = serde_yaml::from_str(text).unwrap();
            let (mut out, mut bad) = (Vec::new(), Vec::new());
            collect_vips(&v, String::new(), &mut out, &mut bad, &mut Vec::new(), None);
            let mut pools = Vec::new();
            super::collect_pool_requests(&v, String::new(), &mut pools);
            (out.len(), bad, pools)
        };
        assert_eq!(
            read("svc:\n  annotations:\n    metallb.io/loadBalancerIPs: \"\"\n"),
            (0, vec![], vec![])
        );
        assert_eq!(
            read(
                "svc:\n  type: ClusterIP\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: 10.0.0.1\n    metallb.universe.tf/address-pool: p\n"
            ),
            (0, vec![], vec![])
        );
        // An empty or omitted type is the charts' default, LoadBalancer.
        for ty in ["type: LoadBalancer\n  ", "type: \"\"\n  ", ""] {
            assert_eq!(
                read(&format!(
                    "svc:\n  {ty}annotations:\n    metallb.universe.tf/loadBalancerIPs: 10.0.0.1\n    metallb.universe.tf/address-pool: p\n"
                )),
                (1, vec![], vec![("svc".to_string(), "p".to_string())]),
                "{ty:?}"
            );
        }
        // An empty pool annotation is no request: MetalLB applies the constraint only when
        // the annotation is non-empty.
        assert_eq!(
            read(
                "svc:\n  annotations:\n    metallb.universe.tf/loadBalancerIPs: 10.0.0.1\n    metallb.universe.tf/address-pool: \"\"\n"
            ),
            (1, vec![], vec![])
        );
    }
}
