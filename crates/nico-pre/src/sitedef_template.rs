/*
 * SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! `nico-pre site-def --template`: a complete site definition to fill in, every key of
//! the schema in order with its meaning beside it, the `decisions` section from the
//! register, and `REQUIRED` where the provider has to supply a value. With an existing
//! site definition, its values are carried into the fresh template.

use std::fmt::Write as _;

use indexmap::IndexMap;
use serde_yaml::Value;

use crate::register::Register;
use crate::sitedef::DecisionValue;

/// The word a value to be supplied is written as; `validate` refuses a file that still
/// carries it and names the keys.
pub(crate) const REQUIRED: &str = "REQUIRED";

/// One line, or one key with its value, of the template.
enum Entry {
    /// A line written as is (a comment, or a key that opens a mapping the next entries
    /// fill in).
    Text(&'static str),
    /// A key with a value the provider supplies. `path` is the key's place in the file,
    /// `required` says whether it is written live or commented out until wanted; `sample`
    /// is a value of the right type, for the test that parses a filled template.
    Leaf {
        path: &'static [&'static str],
        comment: &'static str,
        required: bool,
        sample: &'static str,
    },
    /// A key written live with a conventional value the provider may keep: the collateral
    /// paths, which name files written later (`config.collaterals.present` checks they
    /// exist) and follow the helm-prereqs layout unless the site chooses otherwise.
    Preset {
        path: &'static [&'static str],
        comment: &'static str,
        value: &'static str,
    },
    /// A key whose value spans lines (a list, a table): the body is written below the
    /// key, each line indented one level further. Commented out when not required.
    Block {
        path: &'static [&'static str],
        comment: &'static str,
        required: bool,
        body: &'static str,
        sample: &'static str,
    },
}

use Entry::{Block, Leaf, Preset, Text};

/// The schema, in the order the file reads best. `SITE-DEF.md` has the full meaning of
/// each key; the comments here are the one line a provider needs while filling it in.
const TEMPLATE: &[Entry] = &[
    Text("# site-def.yaml: the statement of intent for one NICo site, read only by nico-pre."),
    Text(
        "# setup.sh, the ISO builder and nico-api never read it. Name secret sources, never values.",
    ),
    Text(
        "# REQUIRED marks a value you must supply; a commented key is optional, uncomment it to use it.",
    ),
    Text(
        "# Keys are documented in SITE-DEF.md; `nico-pre validate --site-def <this file>` checks it.",
    ),
    Text("schemaVersion: 1"),
    Text(""),
    Text("site:"),
    Leaf {
        path: &["site", "name"],
        comment: "the site's short name: letters, digits, `.`, `_`, `-`; as the TOML's `sitename`",
        required: true,
        sample: "site1",
    },
    Leaf {
        path: &["site", "datacenter"],
        comment: "the datacenter the site is in",
        required: true,
        sample: "dc1",
    },
    Leaf {
        path: &["site", "dnsZone"],
        comment: "the site's DNS zone, a DNS name",
        required: true,
        sample: "site1.dc1.example.net",
    },
    Leaf {
        path: &["site", "apiHostname"],
        comment: "the external name of the Core API, a DNS name that must resolve to the API VIP",
        required: true,
        sample: "api.site1.dc1.example.net",
    },
    Leaf {
        path: &["site", "uuidSource"],
        comment: "`setup` (setup.sh mints and seeds the site UUID) or the UUID itself, when the site already has one",
        required: true,
        sample: "setup",
    },
    Leaf {
        path: &["site", "description"],
        comment: "free text, never checked",
        required: false,
        sample: "first NICo site in dc1",
    },
    Text(""),
    Text(
        "collaterals:                       # the NICo configuration files, paths relative to this file",
    ),
    Leaf {
        path: &["collaterals", "cpDpuSiteYaml"],
        comment: "the CP-DPU ISO builder's site yaml; omit when the site controllers carry no DPU",
        required: false,
        sample: "./control-plane-dpu/site.yaml",
    },
    Preset {
        path: &["collaterals", "helmPrereqsValues"],
        comment: "helm-prereqs values.yaml; checked for at the config step",
        value: "./helm-prereqs/values.yaml",
    },
    Preset {
        path: &["collaterals", "coreValues"],
        comment: "the Core values file, which carries the NICo TOML; checked for at the config step",
        value: "./helm-prereqs/values/nico-core.yaml",
    },
    Preset {
        path: &["collaterals", "restValues"],
        comment: "the REST values file; checked for at the config step",
        value: "./helm-prereqs/values/nico-rest.yaml",
    },
    Preset {
        path: &["collaterals", "siteAgentValues"],
        comment: "the site-agent values file; checked for at the config step",
        value: "./helm-prereqs/values/nico-site-agent.yaml",
    },
    Leaf {
        path: &["collaterals", "metallbConfig"],
        comment: "the MetalLB manifest or kustomize directory given to setup.sh; omit when another tool renders MetalLB",
        required: false,
        sample: "./helm-prereqs/values/metallb-config.yaml",
    },
    Leaf {
        path: &["collaterals", "expectedMachines"],
        comment: "the expected-machines file; needed from step 7",
        required: false,
        sample: "./expected-machines.yaml",
    },
    Preset {
        path: &["results"],
        comment: "where nico-pre writes its result files, relative to this file; the only path it writes",
        value: "./results",
    },
    Text("hosts:"),
    Block {
        path: &["hosts", "jumphost"],
        comment: "the jumphost the provider works from",
        required: false,
        body: "# name: REQUIRED   # optional: the jumphost's name\naddress: REQUIRED",
        sample: "name: dc1-jump\naddress: 203.0.113.10",
    },
    Block {
        path: &["hosts", "stagingHost"],
        comment: "where setup.sh runs; `sshUser` optional",
        required: true,
        body: "address: REQUIRED\n# sshUser: REQUIRED",
        sample: "address: 10.10.0.5\nsshUser: nico",
    },
    Block {
        path: &["hosts", "buildHost"],
        comment: "where the ISO and images are built, when not the staging host",
        required: false,
        body: "address: REQUIRED",
        sample: "address: build.example.net",
    },
    Block {
        path: &["hosts", "registryHost"],
        comment: "the image registry the site pulls from; `caSource` names the CA, not a secret",
        required: false,
        body: "url: REQUIRED\n# caSource: file:./certs/registry-ca.pem",
        sample: "url: registry.site1.dc1.example.net\ncaSource: file:./certs/registry-ca.pem",
    },
    Leaf {
        path: &["hosts", "bmcProbeHost"],
        comment: "a host in the BMC segment that can run the probe container",
        required: false,
        sample: "10.10.250.20",
    },
    Block {
        path: &["hosts", "probeHosts"],
        comment: "vantage points for the fabric checks before the controllers are up",
        required: false,
        body: "# admin: REQUIRED   # optional: a host on the admin segment\n# hostInband:   # optional: one per hostInband segment, by its name\n#   - { name: REQUIRED, address: REQUIRED }",
        sample: "admin: 10.10.60.250\nhostInband:\n  - { name: rack1, address: 10.10.72.250 }",
    },
    Block {
        path: &["hosts", "siteControllers"],
        comment: "one entry per site controller; `model` selects the HCL firmware pins",
        required: true,
        body: "- hostName: REQUIRED\n  hostSerial: REQUIRED\n  model: REQUIRED                # as the HCL names it, `Dell R760`\n  nodeId: REQUIRED               # 1, 2, 3: its ASN is bgpAsnStart + nodeId unless asnLayout says otherwise\n  bmc: REQUIRED                  # the host BMC address\n  # dpuBmc: REQUIRED             # the control-plane DPU's BMC\n  # p0Mac: \"aa:bb:cc:dd:ee:01\"\n  # dpuSsh: { address: REQUIRED, user: ubuntu }     # the DPU's OS over its OOB address, for the fabric checks\n  # uplinks: [{ port: p0, tor: REQUIRED, torPort: Ethernet1/1 }, { port: p1, tor: REQUIRED, torPort: Ethernet1/1 }]   # what LLDP should report\n  # torPeers: [{ address: REQUIRED, asn: REQUIRED }]   # plain-NIC controllers only: MetalLB peers with the ToRs",
        sample: "- hostName: sc1\n  hostSerial: ABC1231\n  model: Dell R760\n  nodeId: 1\n  bmc: 10.10.248.49\n  dpuBmc: 10.10.248.52\n  p0Mac: \"aa:bb:cc:dd:ee:01\"\n  dpuSsh: { address: 10.10.248.55, user: ubuntu }\n  uplinks: [{ port: p0, tor: dc1-tor-01, torPort: Ethernet1/1 }]\n  torPeers: [{ address: 10.10.248.1, asn: 65034 }]",
    },
    Text(""),
    Text("network:"),
    Leaf {
        path: &["network", "datacenterAsn"],
        comment: "the fabric's ASN; every route target carries it",
        required: true,
        sample: "65034",
    },
    Leaf {
        path: &["network", "bgpAsnStart"],
        comment: "the site's BGP ASN range: MetalLB advertises from the start, node i peers as start + i, the rest is the per-DPU pool",
        required: true,
        sample: "4244766860",
    },
    Leaf {
        path: &["network", "bgpAsnEnd"],
        comment: "end of that range, inclusive",
        required: true,
        sample: "4244767060",
    },
    Block {
        path: &["network", "asnLayout"],
        comment: "only for a site that did not follow the convention above",
        required: false,
        body: "# siteControllerRoutes: REQUIRED   # optional: the MetalLB ASN\n# siteControllers: { 1: REQUIRED }   # optional: nodeId to ASN",
        sample: "siteControllerRoutes: 4268030000\nsiteControllers: { 1: 4268030002 }",
    },
    Leaf {
        path: &["network", "siteControllerMtuSize"],
        comment: "MTU of the site controller uplinks",
        required: true,
        sample: "9000",
    },
    Leaf {
        path: &["network", "forgeControlPlanePrefix"],
        comment: "the control-plane /31s to the DPUs",
        required: true,
        sample: "10.10.248.88/29",
    },
    Leaf {
        path: &["network", "forgeServiceVipPrefix"],
        comment: "the IPv4 service VIP pool",
        required: true,
        sample: "10.10.126.192/27",
    },
    Leaf {
        path: &["network", "forgeServiceVipPrefixV6"],
        comment: "the IPv6 service VIP pool; omit unless a Service takes an IPv6 VIP (serviceVips.dhcpV6)",
        required: false,
        sample: "fd00:10:10:126::/64",
    },
    Leaf {
        path: &["network", "forgeDpuLoopbackPrefix"],
        comment: "loopbacks of the control-plane DPUs; managed DPUs draw from the TOML's [pools.lo-ip]",
        required: true,
        sample: "10.10.63.128/26",
    },
    Leaf {
        path: &["network", "forgeOverlayPrefixes"],
        comment: "tenant overlay space, a list",
        required: true,
        sample: "[10.10.64.0/22]",
    },
    Text(
        "  segments:                        # every other segment: prefix, gateway inside it, MTU",
    ),
    Block {
        path: &["network", "segments", "admin"],
        comment: "the admin segment the DPU-booting hosts take addresses from",
        required: true,
        body: "prefix: REQUIRED\ngateway: REQUIRED\nmtu: REQUIRED",
        sample: "prefix: 10.10.60.0/24\ngateway: 10.10.60.1\nmtu: 9000",
    },
    Block {
        path: &["network", "segments", "controlPlaneOob"],
        comment: "the site controllers' OOB segments: one entry when they and their DPUs share a prefix, else one per controller or per kind of address",
        required: true,
        body: "- prefix: REQUIRED\n  gateway: REQUIRED\n  mtu: REQUIRED",
        sample: "- prefix: 10.10.248.48/28\n  gateway: 10.10.248.62\n  mtu: 1500",
    },
    Block {
        path: &["network", "segments", "managedHostBmc"],
        comment: "the managed hosts' BMC segments, one per switch",
        required: false,
        body: "- { switchName: REQUIRED, prefix: REQUIRED, gateway: REQUIRED, mtu: REQUIRED }",
        sample: "- { switchName: dc1-m01-ipmitor-01, prefix: 10.10.250.0/25, gateway: 10.10.250.1, mtu: 1500 }",
    },
    Block {
        path: &["network", "segments", "hostInband"],
        comment: "one per rack of hosts booting on HostInband: a DPU policy of nic or ignore, or DPU hosts booting from an onboard NIC",
        required: false,
        body: "- { name: REQUIRED, prefix: REQUIRED, gateway: REQUIRED, mtu: REQUIRED }",
        sample: "- { name: rack1, prefix: 10.10.72.0/23, gateway: 10.10.72.1, mtu: 9000 }",
    },
    Block {
        path: &["network", "kubernetes"],
        comment: "the cluster's CIDRs and API VIP",
        required: true,
        body: "podCidr: REQUIRED\nserviceCidr: REQUIRED\napiVip: REQUIRED",
        sample: "podCidr: 10.233.64.0/18\nserviceCidr: 10.233.0.0/18\napiVip: 10.10.126.193",
    },
    Leaf {
        path: &["network", "nameServer"],
        comment: "the upstream resolver",
        required: true,
        sample: "10.10.0.11",
    },
    Leaf {
        path: &["network", "unboundForwardAddresses"],
        comment: "forwarders of the built-in unbound, a list",
        required: false,
        sample: "[10.10.0.11, 10.10.0.12]",
    },
    Leaf {
        path: &["network", "ntpServers"],
        comment: "site NTP, a list",
        required: true,
        sample: "[10.10.0.21, 10.10.0.22]",
    },
    Leaf {
        path: &["network", "pathMtu"],
        comment: "the path MTU every segment must respect",
        required: true,
        sample: "9000",
    },
    Leaf {
        path: &["network", "defaultRoute"],
        comment: "`bgp` (learnt from the ToRs) or `static`",
        required: false,
        sample: "bgp",
    },
    Text("  pools:"),
    Block {
        path: &["network", "pools", "vlan"],
        comment: "the VLAN id pool",
        required: true,
        body: "start: REQUIRED\nend: REQUIRED",
        sample: "start: 100\nend: 501",
    },
    Block {
        path: &["network", "pools", "vni"],
        comment: "the VNI pool",
        required: true,
        body: "start: REQUIRED\nend: REQUIRED",
        sample: "start: 1024500\nend: 1024800",
    },
    Block {
        path: &["network", "pools", "externalVpcVni"],
        comment: "the external VPC VNI pool",
        required: false,
        body: "start: REQUIRED\nend: REQUIRED",
        sample: "start: 51000\nend: 51008",
    },
    Block {
        path: &["network", "pools", "dpuLoopback"],
        comment: "the managed DPUs' loopback pool, the TOML's [pools.lo-ip]: a prefix, or `ranges: [{ start: ..., end: ... }]`; clear of the control-plane DPUs' loopbacks",
        required: false,
        body: "prefix: REQUIRED",
        sample: "prefix: 10.10.62.0/24",
    },
    Block {
        path: &["network", "fnn"],
        comment: "the FNN plan, when the site runs it",
        required: false,
        body: "controlPlaneVni: REQUIRED\n# adminVpcVni: REQUIRED\nvpcVrfLoopbackPrefix: REQUIRED   # overlay-private, never routed outside the VPC VRFs; the control-plane DPUs take the first addresses, [pools.vpc-dpu-lo] the rest, one per DPU and VPC: a /16 costs nothing\npoolsVpcVni: [{ start: REQUIRED, end: REQUIRED }]\nrouteTargets: { managedNodeBmc: 900, siteController: 50100, adminNetwork: 50400 }   # name to number",
        sample: "controlPlaneVni: 60020\nadminVpcVni: 60100\nvpcVrfLoopbackPrefix: 10.10.255.0/24\npoolsVpcVni: [{ start: 60101, end: 61124 }]\nrouteTargets: { managedNodeBmc: 900, siteController: 50100 }",
    },
    Text(
        "  # Pins of values the tool derives from the collaterals; a pinned value a collateral contradicts fails.",
    ),
    Leaf {
        path: &["network", "denyPrefixes"],
        comment: "the TOML's deny_prefixes, a list",
        required: false,
        sample: "[10.10.248.48/28, 10.10.250.0/25]",
    },
    Block {
        path: &["network", "serviceVips"],
        comment: "the VIP of every LoadBalancer Service setup.sh deploys, inside the service VIP prefix of its family; one per pod for dns and ntp",
        required: true,
        body: "api: REQUIRED\ndhcp: REQUIRED\ndns: REQUIRED   # a list, one per nico-dns replica\nntp: REQUIRED   # a list, one per nico-ntp replica\npxe: REQUIRED\nsshConsole: REQUIRED\nunbound: REQUIRED   # omit only with the resolver decision External DNS; a comment while the decision is open\n# dhcpV6: REQUIRED   # optional: the DHCPv6 relay VIP, when nico-dhcp.v6ExternalService is enabled",
        sample: "api: 10.10.126.208\ndhcp: 10.10.126.194\ndns: [10.10.126.195, 10.10.126.196]\nntp: [10.10.126.199, 10.10.126.200, 10.10.126.201]\npxe: 10.10.126.197\nsshConsole: 10.10.126.198\nunbound: 10.10.126.202",
    },
    Text(""),
    Block {
        path: &["counts"],
        comment: "what the prefixes, pools and Postgres are sized against",
        required: true,
        body: "hosts: REQUIRED\ndpus: REQUIRED\ntenants: REQUIRED\nracks: REQUIRED",
        sample: "hosts: 128\ndpus: 128\ntenants: 8\nracks: 4",
    },
    Text(""),
    Block {
        path: &["fleet"],
        comment: "what NICo will manage; selects BIOS profiles, firmware thresholds and seed entries",
        required: false,
        body: "hosts:\n  - { model: REQUIRED, gpu: REQUIRED, count: REQUIRED }\n# dpu: { model: REQUIRED, generation: REQUIRED }   # optional: generation BF3 | BF4",
        sample: "hosts:\n  - { model: Dell XE9680, gpu: H100, count: 128 }\ndpu: { model: BlueField-3 B3220, generation: BF3 }",
    },
    Text(""),
    Text("versions:"),
    Leaf {
        path: &["versions", "infraController"],
        comment: "release tag of the checkout and the Core image",
        required: true,
        sample: "v2026.10.15",
    },
    Leaf {
        path: &["versions", "nicoRest"],
        comment: "the REST release tag",
        required: true,
        sample: "v1.2.0",
    },
    Leaf {
        path: &["versions", "nvRms"],
        comment: "when RMS is installed",
        required: false,
        sample: "v0.8.0",
    },
    Leaf {
        path: &["versions", "bootArtifacts"],
        comment: "the tag of the boot-artifact images nico-pxe copies in, when they are not the Core tag",
        required: false,
        sample: "v2026.10.15",
    },
    Leaf {
        path: &["versions", "docaPlatform"],
        comment: "the DPF release, when DPF is installed",
        required: false,
        sample: "v26.4.0",
    },
    Leaf {
        path: &["versions", "bfb"],
        comment: "the BFB file name, BF3 fleets",
        required: false,
        sample: "bf-bundle-3.2.2-125_26.02_ubuntu-22.04_prod.bfb",
    },
    Leaf {
        path: &["versions", "doca"],
        comment: "the DOCA version on the DPUs",
        required: false,
        sample: "3.2.2",
    },
    Leaf {
        path: &["versions", "hbn"],
        comment: "the HBN version on the DPUs",
        required: false,
        sample: "3.2.2",
    },
    Leaf {
        path: &["versions", "kubernetesBaseline"],
        comment: "the Kubernetes version the cluster runs",
        required: true,
        sample: "v1.30.4",
    },
    Text(""),
    Block {
        path: &["credentials"],
        comment: "site-wide credentials by source only (`from: env|file|vault` with `name` or `path`); read from step 7",
        required: false,
        body: "bmcRoot: { from: REQUIRED, path: REQUIRED }   # the BMC root password NICo pushes to every BMC\n# uefi: { from: env, name: REQUIRED }",
        sample: "bmcRoot: { from: file, path: ~/.nico/site1/bmc-root }\nuefi: { from: env, name: NICO_SITE_UEFI_PASSWORD }",
    },
    Text(""),
    Text(
        "setup:                             # what you will run; secrets by source, never by value",
    ),
    Leaf {
        path: &["setup", "command"],
        comment: "the exact setup.sh command line, or the command of the tool that deploys the site",
        required: true,
        sample: "./setup.sh -y --core-values values/nico-core.yaml --skip-rms",
    },
    Block {
        path: &["setup", "env"],
        comment: "the variables setup.sh reads; a secret as `{ from: env }` or `{ from: file, path: ... }`",
        required: true,
        body: "# KUBECONFIG: ~/.kube/config   # optional: the kubeconfig the platform stage reads once the cluster is up; unset means kubectl's default on the staging host\nNICO_IMAGE_REGISTRY: REQUIRED\nNICO_CORE_IMAGE_TAG: REQUIRED\nNICO_REST_IMAGE_TAG: REQUIRED\n# REGISTRY_PULL_USERNAME: REQUIRED\n# REGISTRY_PULL_SECRET: { from: env }",
        sample: "KUBECONFIG: ~/.kube/site1\nNICO_IMAGE_REGISTRY: registry.site1.dc1.example.net/nico\nNICO_CORE_IMAGE_TAG: v2026.10.15\nNICO_REST_IMAGE_TAG: v1.2.0\nREGISTRY_PULL_SECRET: { from: env }",
    },
];

/// The template, with `existing`'s values carried into it where it has them and the
/// `decisions` section written from `decisions` and the register.
pub(crate) fn site_def(
    existing: Option<&Value>,
    decisions: &IndexMap<String, DecisionValue>,
    reg: &Register,
) -> String {
    render(existing, decisions, reg, false)
}

/// The site's `setup.command` with the file's own `setup.env`, so a reference in it resolves
/// as the gate resolves it (`NICO_CORE_IMAGE_TAG="$CORE_TAG"`). An unfilled placeholder is no
/// command: nothing is read from it.
fn command_setup_of(existing: Option<&Value>) -> Option<crate::sitedef::Setup> {
    existing
        .and_then(|v| at(v, &["setup", "command"]))
        .and_then(Value::as_str)
        .filter(|c| c.trim() != REQUIRED)
        .map(|c| crate::sitedef::Setup {
            command: c.to_string(),
            env: existing
                .and_then(|v| at(v, &["setup", "env"]))
                .and_then(|e| serde_yaml::from_value(e.clone()).ok())
                .unwrap_or_default(),
        })
}

fn render(
    existing: Option<&Value>,
    decisions: &IndexMap<String, DecisionValue>,
    reg: &Register,
    samples: bool,
) -> String {
    let mut out = String::new();
    let mut decisions_written = false;
    // A site another tool deploys (its `setup.command` does not run setup.sh) owes no
    // setup.sh variable: `setup.env` is then optional, and what it holds is kept as is.
    let command_setup = command_setup_of(existing);
    let parsed_command = command_setup
        .as_ref()
        .map(crate::setup_cmd::SetupCommand::parse);
    let other_deployer = parsed_command.as_ref().is_some_and(|c| !c.runs_setup_sh());
    // A variable the command itself sets (`NICO_CORE_IMAGE_TAG=v2 ./setup.sh`) is supplied,
    // as the gate reads it: `setup.env` is not asked for it.
    // The command's variable falls back to the file's own `setup.env`, where an unfilled
    // placeholder is no value: the line stays asked for.
    let command_supplies = |name: &str| -> bool {
        match (&parsed_command, &command_setup) {
            (Some(c), Some(s)) => {
                matches!(c.variable(name, s), crate::setup_cmd::Resolved::Plain(v) if !v.is_empty() && v != REQUIRED)
            }
            _ => false,
        }
    };
    for e in TEMPLATE {
        match e {
            Text(line) => {
                // A separator line after an entry's own blank line would double it.
                if line.is_empty() && out.ends_with("\n\n") {
                    continue;
                }
                let _ = writeln!(out, "{line}");
            }
            Leaf {
                path,
                comment,
                required,
                sample,
            } => {
                let indent = "  ".repeat(path.len() - 1);
                let key = path[path.len() - 1];
                match existing.and_then(|v| at(v, path)) {
                    Some(v) => {
                        let _ = writeln!(out, "{indent}{key}: {}   # {comment}", scalar(v));
                    }
                    None if samples => {
                        let _ = writeln!(out, "{indent}{key}: {sample}   # {comment}");
                    }
                    None if *required => {
                        let _ = writeln!(out, "{indent}{key}: {REQUIRED}   # {comment}");
                    }
                    None => {
                        let _ = writeln!(out, "{indent}# {key}: {sample}   # optional: {comment}");
                    }
                }
                out.push('\n');
            }
            Preset {
                path,
                comment,
                value,
            } => {
                let indent = "  ".repeat(path.len() - 1);
                let key = path[path.len() - 1];
                let shown = existing
                    .and_then(|v| at(v, path))
                    .map_or_else(|| (*value).to_string(), scalar);
                let _ = writeln!(out, "{indent}{key}: {shown}   # {comment}");
                out.push('\n');
                // The decisions section follows `results`, as the example lays the file out.
                if *path == ["results"] && !decisions_written {
                    out.push_str(&crate::template::decisions_section(decisions, reg));
                    // A decision the register does not know is kept and named, not dropped:
                    // `validate` reports it against the register.
                    for (id, v) in decisions
                        .iter()
                        .filter(|(id, _)| !reg.decisions.iter().any(|d| &d.id == *id))
                    {
                        // The id as a YAML key: quoted when plain text would read otherwise
                        // (`# resolver` unquoted is a comment).
                        let _ = writeln!(
                            out,
                            "  {}: {}   # not an entry of the register",
                            scalar(&Value::String(id.clone())),
                            v.render()
                        );
                    }
                    decisions_written = true;
                }
            }
            Block {
                path,
                comment,
                required,
                body,
                sample,
            } => {
                let indent = "  ".repeat(path.len() - 1);
                let key = path[path.len() - 1];
                // A key another key stands in for, or one the decisions say to leave out, is
                // not asked for: `prefix` beside `ranges`, `unbound` with External DNS,
                // `setup.env` for another deployer.
                // The resolver decision, read as the gate reads the option (any accepted
                // spelling): External DNS leaves `unbound` out; while the decision is open
                // the line is asked for as a comment (the config checklist decides the
                // resolver then).
                let resolver = decisions.get("recursive-resolver-for-managed-machines");
                let external_dns = reg
                    .decisions
                    .iter()
                    .find(|d| d.id == "recursive-resolver-for-managed-machines")
                    .is_some_and(|d| {
                        resolver.is_some_and(|dv| {
                            dv.values()
                                .iter()
                                .any(|v| d.option(v).is_some_and(|o| o.name == "External DNS"))
                        })
                    });
                let stood_in_for = |name: &str, present: &serde_yaml::Mapping| -> bool {
                    match (*path, name) {
                        (["setup", "env"], name) => other_deployer || command_supplies(name),
                        (["network", "pools", "dpuLoopback"], "prefix") => {
                            present.contains_key("ranges")
                        }
                        (["network", "serviceVips"], "unbound") => external_dns,
                        _ => false,
                    }
                };
                let optional_for_now = |name: &str| -> bool {
                    *path == ["network", "serviceVips"] && name == "unbound" && resolver.is_none()
                };
                // Whether any of the lines is a member, not a comment.
                let live =
                    |lines: &[String]| lines.iter().any(|l| !l.trim_start().starts_with('#'));
                // The body's lines for the keys `present` lacks, each key's own line with
                // the lines indented under it or its list items.
                let body_lines: Vec<&str> = body.lines().collect();
                let missing_lines = |body: &[&str], present: &serde_yaml::Mapping| -> Vec<String> {
                    let mut lines = Vec::new();
                    let mut comment_out = false;
                    // A fresh block starts copying at once: a body that is a list has no
                    // key line of its own before its items.
                    let mut copying = present.is_empty();
                    for &line in body {
                        // A commented member keeps its own indentation behind the `# `.
                        let member = line.strip_prefix("# ").unwrap_or(line);
                        if !member.starts_with(' ') && !member.starts_with('-') {
                            let name = member.split(':').next().unwrap_or("").trim();
                            copying = !name.is_empty()
                                && !present.contains_key(name)
                                && !stood_in_for(name, present);
                            comment_out = optional_for_now(name) && !line.starts_with('#');
                        }
                        if copying {
                            lines.push(if comment_out {
                                format!("# {line}")
                            } else {
                                line.to_string()
                            });
                        }
                    }
                    lines
                };
                // An older file's explicit `null` for a block is an absent block.
                match existing.and_then(|v| at(v, path)).filter(|v| !v.is_null()) {
                    // An explicitly empty list stays one: a key with no items under it
                    // reads back as null, which the next refresh takes as an absent block.
                    Some(v) if v.as_sequence().is_some_and(Vec::is_empty) => {
                        let _ = writeln!(out, "{indent}{key}: []   # {comment}");
                    }
                    Some(v) => {
                        let _ = writeln!(out, "{indent}{key}:   # {comment}");
                        // An older file's `dns0`/`dns1` are carried as today's `dns` list.
                        let migrated = (*path == ["network", "serviceVips"])
                            .then(|| dns_list_migrated(v))
                            .flatten();
                        let v = migrated.as_ref().unwrap_or(v);
                        // A key the schema gained after the file was written is shown as
                        // the fresh template shows it (`REQUIRED`, or commented out when
                        // optional); the supplied values stay. An empty mapping gaining
                        // keys is written as their block, not as `{}` with keys after it,
                        // which YAML cannot read.
                        // A list of block mappings (`siteControllers`): each item gains the
                        // keys the schema asks for and it lacks, as a carried mapping does;
                        // the body is one item, its lines less the item marker. A list of
                        // flow items (`- { name: REQUIRED, ... }`) is carried as written.
                        let block_items = body.starts_with("- ")
                            && !body[2..].trim_start().starts_with(['{', '[']);
                        if let Some(items) = v.as_sequence().filter(|_| block_items) {
                            let item_body: Vec<&str> = body_lines
                                .iter()
                                .map(|l| {
                                    l.strip_prefix("- ")
                                        .or_else(|| l.strip_prefix("  "))
                                        .unwrap_or(l)
                                })
                                .collect();
                            for item in items {
                                let added = item
                                    .as_mapping()
                                    .map(|m| missing_lines(&item_body, m))
                                    .unwrap_or_default();
                                let empty =
                                    item.as_mapping().is_some_and(serde_yaml::Mapping::is_empty);
                                // An empty item gaining members is one block mapping, not
                                // `{}` with members after it, which YAML cannot read.
                                let mut lines: Vec<String> = Vec::new();
                                if !(empty && live(&added)) {
                                    lines.extend(block(item).lines().map(str::to_string));
                                }
                                lines.extend(added);
                                for (j, line) in lines.iter().enumerate() {
                                    let marker = if j == 0 { "- " } else { "  " };
                                    let _ = writeln!(out, "{indent}  {marker}{line}");
                                }
                            }
                        } else {
                            // A carried placeholder the file no longer needs (`setup.env`
                            // of a command another tool runs, `unbound` once the resolver
                            // is External DNS, `prefix` beside `ranges`) is dropped like a
                            // fresh one; a supplied value stays.
                            let trimmed = v.as_mapping().map(|m| {
                                Value::Mapping(
                                    m.iter()
                                        .filter(|(k, val)| {
                                            !(val.as_str() == Some(REQUIRED)
                                                && k.as_str().is_some_and(|n| stood_in_for(n, m)))
                                        })
                                        .map(|(k, val)| (k.clone(), val.clone()))
                                        .collect(),
                                )
                            });
                            let v = trimmed.as_ref().unwrap_or(v);
                            let added = v
                                .as_mapping()
                                .map(|m| missing_lines(&body_lines, m))
                                .unwrap_or_default();
                            let empty = v.as_mapping().is_some_and(serde_yaml::Mapping::is_empty);
                            // Comments alone give the mapping no member: `{}` then stays.
                            if !(empty && live(&added)) {
                                for line in block(v).lines() {
                                    let _ = writeln!(out, "{indent}  {line}");
                                }
                            }
                            for line in added {
                                let _ = writeln!(out, "{indent}  {line}");
                            }
                        }
                    }
                    None if samples => {
                        let _ = writeln!(out, "{indent}{key}:   # {comment}");
                        for line in sample.lines() {
                            let _ = writeln!(out, "{indent}  {line}");
                        }
                    }
                    None if *required && !(matches!(*path, ["setup", "env"]) && other_deployer) => {
                        // The same omissions as a carried block: no `unbound` for External
                        // DNS; a block left with comments alone is an empty mapping.
                        let lines = missing_lines(&body_lines, &serde_yaml::Mapping::new());
                        if live(&lines) {
                            let _ = writeln!(out, "{indent}{key}:   # {comment}");
                        } else {
                            let _ = writeln!(out, "{indent}{key}: {{}}   # {comment}");
                        }
                        for line in lines {
                            let _ = writeln!(out, "{indent}  {line}");
                        }
                    }
                    None => {
                        let _ = writeln!(out, "{indent}# {key}:   # optional: {comment}");
                        for line in body.lines() {
                            let _ = writeln!(out, "{indent}#   {line}");
                        }
                    }
                }
                out.push('\n');
            }
        }
    }
    out
}

/// The value at `path` in a YAML tree, when every step is a mapping that has the key.
fn at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(v, |cur, key| cur.get(key))
}

/// The schema's keys, dotted, with whether the template marks each `REQUIRED`.
fn schema_keys() -> Vec<(String, bool)> {
    TEMPLATE
        .iter()
        .filter_map(|e| match e {
            Leaf { path, required, .. } | Block { path, required, .. } => {
                Some((path.join("."), *required))
            }
            Preset { path, .. } => Some((path.join("."), false)),
            Text(_) => None,
        })
        .collect()
}

/// The schema keys and register entries a site definition does not mention at all, live
/// or commented out: what a file written against an older schema lacks. A key is
/// mentioned when some line of the text names it (`key:`); the match is by the last
/// path segment, so a segment repeated under several parents counts as mentioned.
pub(crate) fn unmentioned(text: &str, existing: &Value, reg: &Register) -> Vec<String> {
    unmentioned_by(text, existing, reg, None)
}

/// The part of `unmentioned` a provider has to answer: the `REQUIRED` schema keys and the
/// stated decisions the rules do not imply. An optional key, a derived decision or an
/// implied one left out is a default, listed as assumed, so a file missing only those is
/// complete, not older.
pub(crate) fn unmentioned_to_ask(
    text: &str,
    existing: &Value,
    decisions: &IndexMap<String, DecisionValue>,
    reg: &Register,
) -> Vec<String> {
    unmentioned_by(text, existing, reg, Some(decisions))
}

/// `to_ask_only` holds the decisions the file states when only what must be asked is wanted.
fn unmentioned_by(
    text: &str,
    existing: &Value,
    reg: &Register,
    to_ask_only: Option<&IndexMap<String, DecisionValue>>,
) -> Vec<String> {
    let implied = to_ask_only.map(|d| crate::gate::effective_decisions_from(d, reg).implied_by);
    let mentions = |name: &str| {
        text.lines().any(|l| {
            let code = l.trim_start().trim_start_matches('#').trim_start();
            code.starts_with(name) && code[name.len()..].starts_with(':')
        })
    };
    // A site another tool deploys owes no `setup.env`, as the renderer reads it.
    let other_deployer = command_setup_of(Some(existing))
        .as_ref()
        .map(crate::setup_cmd::SetupCommand::parse)
        .is_some_and(|c| !c.runs_setup_sh());
    let mut out = Vec::new();
    for (dotted, required) in schema_keys() {
        let parts: Vec<&str> = dotted.split('.').collect();
        let owed = required && !(other_deployer && dotted == "setup.env");
        if (owed || to_ask_only.is_none())
            && at(existing, &parts).is_none()
            && !mentions(parts[parts.len() - 1])
        {
            out.push(dotted);
        }
    }
    for d in &reg.decisions {
        let to_ask = match &implied {
            None => true,
            Some(implied) => d.stated && !implied.contains_key(&d.id),
        };
        if to_ask && !mentions(&d.id) {
            out.push(format!("decisions.{}", d.id));
        }
    }
    out
}

/// What a site definition leaves to defaults and rules, not a failure of it: the optional
/// keys it omits and the stated decisions it leaves to the rules. Derived decisions it
/// does not pin are not listed: the config step reads them from the files.
pub(crate) struct Assumed {
    optional_absent: Vec<String>,
    /// `(id, implied by)`.
    implied: Vec<(String, String)>,
}

pub(crate) fn assumed(
    existing: &Value,
    decisions: &IndexMap<String, DecisionValue>,
    reg: &Register,
) -> Assumed {
    let optional_absent = schema_keys()
        .into_iter()
        .filter(|(dotted, required)| {
            let parts: Vec<&str> = dotted.split('.').collect();
            !required && at(existing, &parts).is_none()
        })
        .map(|(dotted, _)| dotted)
        .collect();
    let effective = crate::gate::effective_decisions_from(decisions, reg);
    let implied = reg
        .stated()
        .filter(|d| !decisions.contains_key(&d.id))
        .filter_map(|d| {
            effective
                .implied_by
                .get(&d.id)
                .map(|by| (d.id.clone(), by.clone()))
        })
        .collect();
    Assumed {
        optional_absent,
        implied,
    }
}

impl Assumed {
    /// The summary as printed after a report, each list wrapped to `width`; empty when
    /// nothing is assumed.
    pub(crate) fn text(&self, width: usize) -> String {
        let mut out = String::new();
        if self.optional_absent.is_empty() && self.implied.is_empty() {
            return out;
        }
        out.push_str("Assumed, not failures:\n");
        // One section per list: its heading with the count, the names wrapped under it.
        let mut section = |head: &str, items: &[String]| {
            if items.is_empty() {
                return;
            }
            let _ = writeln!(out, "\n  {head} ({}):", items.len());
            for l in crate::report::wrap(&items.join(", "), width.saturating_sub(4).max(20)) {
                let _ = writeln!(out, "    {l}");
            }
        };
        section(
            "Optional keys absent, taking their default",
            &self.optional_absent,
        );
        let implied: Vec<String> = self
            .implied
            .iter()
            .map(|(id, by)| format!("{id} (by {by})"))
            .collect();
        section("Stated decisions left to the rules", &implied);
        out
    }
}

/// A value as YAML writes it on one line: a scalar as is, a list or table in flow style.
fn scalar(v: &Value) -> String {
    match v {
        // A value `carried` marked as the placeholder's text in quotes stays quoted, or the
        // refreshed file would carry a live placeholder.
        Value::Tagged(t) if t.tag == QUOTED_PLACEHOLDER => format!("\"{REQUIRED}\""),
        // A string spanning lines stays on the key's line, double-quoted with its breaks
        // escaped, so it parses back to the same value and the trailing comment stays
        // outside it; YAML's block form would need re-indenting under the key.
        Value::String(s) if s.contains(['\n', '\r', '\t']) => format!(
            "\"{}\"",
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\t', "\\t")
        ),
        Value::Sequence(items) => format!(
            "[{}]",
            items.iter().map(scalar).collect::<Vec<_>>().join(", ")
        ),
        Value::Mapping(m) => format!(
            "{{ {} }}",
            m.iter()
                .map(|(k, v)| format!("{}: {}", scalar(k), scalar(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => serde_yaml::to_string(v)
            .unwrap_or_default()
            .trim_end()
            .to_string(),
    }
}

/// An older site definition's `serviceVips.dns0` / `dns1` as today's `dns` list, in order
/// and at the first one's place; `None` when the file already has `dns` or neither key.
fn dns_list_migrated(vips: &Value) -> Option<Value> {
    let m = vips.as_mapping()?;
    if m.contains_key("dns") || !(m.contains_key("dns0") || m.contains_key("dns1")) {
        return None;
    }
    let list: Vec<Value> = ["dns0", "dns1"]
        .iter()
        .filter_map(|k| m.get(*k).cloned())
        .collect();
    let mut out = serde_yaml::Mapping::new();
    let mut placed = false;
    for (k, v) in m {
        match k.as_str() {
            Some("dns0" | "dns1") => {
                if !placed {
                    out.insert(Value::String("dns".into()), Value::Sequence(list.clone()));
                    placed = true;
                }
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Some(Value::Mapping(out))
}

/// A list or table as YAML writes it in block style, no trailing newline.
fn block(v: &Value) -> String {
    // A value `carried` marked as the placeholder's text in quotes stays quoted: the tag
    // is the whole value of its node (`key: !quoted REQUIRED`, `- !quoted REQUIRED`); the
    // same text inside an authored string is serialised quoted and left alone.
    let tagged = format!("{QUOTED_PLACEHOLDER} {REQUIRED}");
    serde_yaml::to_string(v)
        .unwrap_or_default()
        .trim_end()
        .lines()
        .map(|l| match l.strip_suffix(tagged.as_str()) {
            Some(head)
                if head.ends_with(": ") || head.ends_with("- ") || head.trim().is_empty() =>
            {
                format!("{head}\"{REQUIRED}\"")
            }
            _ => l.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The tag `carried` puts on a string that is the placeholder's text in quotes
/// (`description: "REQUIRED"`), a value and not a placeholder, so the renderer keeps the
/// quotes.
const QUOTED_PLACEHOLDER: &str = "!quoted";

/// An existing site definition's text as the value the template carries: a `REQUIRED`
/// the file still has unquoted is the placeholder, written as one again; the same text
/// in quotes is a value, marked so it is written in quotes again.
pub(crate) fn carried(text: &str) -> Result<Value, serde_yaml::Error> {
    let mut value: Value = serde_yaml::from_str(text)?;
    // Indexed as scanned, block and flow list items alike (`siteControllers[1].hostSerial`).
    let placeholders: std::collections::HashSet<String> =
        scan(text).into_iter().map(|(_, k)| k).collect();
    fn mark(
        v: &mut Value,
        path: &mut Vec<String>,
        placeholders: &std::collections::HashSet<String>,
    ) {
        match v {
            Value::String(s)
                if s == REQUIRED && {
                    let here = path.join(".");
                    // A scalar item of a list the scan records as one placeholder
                    // (`dns: [REQUIRED]`) is covered by the list's own entry.
                    let list = here
                        .rsplit_once('[')
                        .filter(|(_, index)| index.ends_with(']'))
                        .map(|(head, _)| head.to_string());
                    !placeholders.contains(&here)
                        && !list.is_some_and(|l| placeholders.contains(&l))
                } =>
            {
                *v = Value::Tagged(Box::new(serde_yaml::value::TaggedValue {
                    tag: serde_yaml::value::Tag::new(QUOTED_PLACEHOLDER),
                    value: Value::String(REQUIRED.to_string()),
                }));
            }
            Value::Mapping(m) => {
                for (k, v) in m.iter_mut() {
                    path.push(k.as_str().unwrap_or_default().to_string());
                    mark(v, path, placeholders);
                    path.pop();
                }
            }
            // Each item under its index (`siteControllers[1]`), as `scan` writes it.
            Value::Sequence(items) => {
                let key = path.pop();
                for (i, v) in items.iter_mut().enumerate() {
                    if let Some(k) = &key {
                        path.push(format!("{k}[{i}]"));
                    }
                    mark(v, path, placeholders);
                    if key.is_some() {
                        path.pop();
                    }
                }
                path.extend(key);
            }
            _ => {}
        }
    }
    mark(&mut value, &mut Vec::new(), &placeholders);
    Ok(value)
}

/// The values of a site definition still written as `REQUIRED`, each as the dotted path
/// of its key (`network.segments.admin.prefix`; list items without an index) with its
/// line number, in file order. Comments are not read.
pub(crate) fn unfilled(text: &str) -> Vec<(usize, String)> {
    scan(text)
        .into_iter()
        .map(|(line, path)| (line, without_indices(&path)))
        .collect()
}

/// `path` less the list indices `scan` writes (`siteControllers[1].bmc`).
fn without_indices(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '[' && chars.peek().is_some_and(char::is_ascii_digit) {
            for n in chars.by_ref() {
                if n == ']' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The open mapping keys as a path, a list key with the index of its current item
/// (`siteControllers[1]`).
fn path_of(stack: &[(usize, String, usize)]) -> Vec<String> {
    stack
        .iter()
        .map(|(_, k, items)| {
            if *items > 0 {
                format!("{k}[{}]", items - 1)
            } else {
                k.clone()
            }
        })
        .collect()
}

/// `unfilled` with each list item indexed (`hosts.siteControllers[1].bmc`), block and
/// flow items alike, so the markers of one item are told from another's.
fn scan(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    // The mapping keys open above the current line, by indentation, each with the number
    // of block list items seen under it.
    let mut stack: Vec<(usize, String, usize)> = Vec::new();
    // The indentation of a key whose value is a block scalar (`key: |`): the lines
    // indented past it are that text, not keys.
    let mut block: Option<usize> = None;
    // A quoted scalar opened on an earlier line and not yet closed: its lines are text.
    let mut quoted: Option<char> = None;
    // The flow mappings and lists opened on earlier lines (`site: {`, `- [`), outermost
    // first: the lines until they close are entries of the key still on the stack, each
    // list item counted so its markers carry its index. `flow_pops` says whether that
    // key leaves the stack when they close: a key's own flow value does, a block list
    // item's does not (the list goes on).
    let mut flow: Vec<Open> = Vec::new();
    let mut flow_pops = true;
    let lines: Vec<&str> = text.lines().collect();
    // A line (or what is left of one after a quote closes) inside an open flow collection:
    // its markers are entries of the key on the stack, and its brackets move the state.
    let flow_line = |code: &str,
                     line_no: usize,
                     stack: &mut Vec<(usize, String, usize)>,
                     out: &mut Vec<(usize, String)>,
                     flow: &mut Vec<Open>,
                     pops: bool,
                     quoted: &mut Option<char>| {
        let (mut rest, mut pos) = (code, 0);
        while let Some(p) = rest.find(REQUIRED) {
            let before = &code[..pos + p];
            let after = &rest[p + REQUIRED.len()..];
            if placeholder_ends(after, true) && !in_quotes(before) {
                let open = flow_walk_from(flow.clone(), before).0;
                match key_before(before) {
                    Some(inner) => {
                        let mut path = flow_path(path_of(stack), &open);
                        path.push(inner.to_string());
                        out.push((line_no, path.join(".")));
                    }
                    // A bare item of an open list is the list's placeholder.
                    None if before.trim().is_empty() || before.trim_end().ends_with([',', '[']) => {
                        out.push((line_no, flow_path(path_of(stack), &open).join(".")));
                    }
                    None => {}
                }
            }
            pos += p + REQUIRED.len();
            rest = after;
        }
        let (open, open_quote) = flow_walk_from(std::mem::take(flow), code);
        *flow = open;
        // A quoted value left open runs on to the next lines, text to its close.
        *quoted = open_quote;
        if flow.is_empty() && pops {
            stack.pop();
        }
    };
    for (i, &line) in lines.iter().enumerate() {
        if let Some(q) = quoted {
            if let Some(end) = closes_quote(line, q) {
                quoted = None;
                // The rest of the line may close the flow collection the value sits in.
                if !flow.is_empty() {
                    let rest = &line[end..];
                    let code = comment_start(rest).map_or(rest, |p| &rest[..p]);
                    flow_line(
                        code,
                        i + 1,
                        &mut stack,
                        &mut out,
                        &mut flow,
                        flow_pops,
                        &mut quoted,
                    );
                }
            }
            continue;
        }
        if !flow.is_empty() {
            let code = comment_start(line).map_or(line, |p| &line[..p]);
            flow_line(
                code,
                i + 1,
                &mut stack,
                &mut out,
                &mut flow,
                flow_pops,
                &mut quoted,
            );
            continue;
        }
        let raw_indent = line.len() - line.trim_start().len();
        if line.trim().is_empty() {
            continue;
        }
        if let Some(at) = block {
            if raw_indent > at {
                continue;
            }
            block = None;
        }
        let code = if line.trim_start().starts_with('#') {
            ""
        } else {
            comment_start(line).map_or(line, |p| &line[..p])
        };
        if code.trim().is_empty() {
            continue;
        }
        let indent = code.len() - code.trim_start().len();
        let item = code.trim_start().strip_prefix("- ");
        // A list item at its key's own indentation (`siteControllers:` then `- hostName:`)
        // is still inside that key; a mapping key at that indentation is a sibling.
        stack.retain(|(at, _, _)| *at < indent || (item.is_some() && *at == indent));
        // A block list item: the key above it counts one more.
        if item.is_some()
            && let Some(top) = stack.last_mut()
        {
            top.2 += 1;
        }
        let body = item.unwrap_or_else(|| code.trim_start());
        // `key:` opens a mapping; `key: value` is a leaf, read for placeholders (a flow
        // map's inner keys included). A list item's key sits one level inside the list's.
        let Some((key, value)) = body.split_once(':') else {
            // A bare marker as a list item (`dns:` then `- REQUIRED`, the block form of
            // `dns: [REQUIRED]`) is the list's placeholder.
            if item.is_some_and(|it| it.trim() == REQUIRED) && !stack.is_empty() {
                let path: Vec<String> = path_of(&stack);
                out.push((i + 1, path.join(".")));
            }
            // A flow collection opening on the item's own line (`- {` then its entries on
            // the lines below, or `- [REQUIRED,`): its lines are this item's until it
            // closes, and the list's key stays on the stack for the next item.
            if let Some(it) = item
                && it.trim_start().starts_with(['{', '['])
                && !stack.is_empty()
            {
                flow_pops = false;
                flow_line(
                    it,
                    i + 1,
                    &mut stack,
                    &mut out,
                    &mut flow,
                    false,
                    &mut quoted,
                );
            }
            continue;
        };
        if key.contains(['{', '[', ' ']) {
            // A flow map or list as a list item (`- { hostName: x, bmc: REQUIRED }`): its
            // placeholders belong to the keys inside it, under the list's key. Left open
            // (`- { hostName: x,` then `bmc: REQUIRED }`), its lines are this item's
            // until it closes, the list's key staying on the stack for the next item.
            let (mut rest, mut pos) = (code, 0);
            while let Some(p) = rest.find(REQUIRED) {
                let before = &code[..pos + p];
                let after = &rest[p + REQUIRED.len()..];
                let ends = placeholder_ends(after, in_flow(before)) && !in_quotes(before);
                if ends && let Some(inner) = key_before(before) {
                    let open = flow_walk_from(Vec::new(), before).0;
                    let mut path = flow_path(path_of(&stack), &open);
                    path.push(inner.to_string());
                    out.push((i + 1, path.join(".")));
                }
                pos += p + REQUIRED.len();
                rest = after;
            }
            let (open, open_quote) = flow_walk_from(Vec::new(), body);
            if !open.is_empty() {
                flow = open;
                flow_pops = false;
                quoted = open_quote;
            }
            continue;
        }
        let key_indent = if item.is_some() { indent + 2 } else { indent };
        if value.trim_start().starts_with(['|', '>']) {
            block = Some(key_indent);
            continue;
        }
        stack.push((key_indent, unquoted(key).to_string(), 0));
        if value.trim().is_empty() {
            continue;
        }
        // A flow list of plain values (`dns: [REQUIRED]`) is one answer, the list, so it is
        // one placeholder of its key whatever it holds; a list of flow maps
        // (`[{ start: REQUIRED, end: REQUIRED }]`) is read key by key below.
        let v = value.trim_start();
        if is_plain_list(v) {
            if v.split([',', '[', ']', ' ']).any(|t| t == REQUIRED) {
                let path: Vec<String> = path_of(&stack);
                out.push((i + 1, path.join(".")));
            }
            // A list left open runs on to the next lines under this key.
            let (open, open_quote) = flow_walk_from(Vec::new(), v);
            if !open.is_empty() {
                flow = open;
                flow_pops = true;
                quoted = open_quote;
            } else {
                stack.pop();
            }
            continue;
        }
        // A quoted scalar is the author's text, placeholder-like or not (`"Approval:
        // REQUIRED]"`), over several lines too; an unquoted `name: REQUIRED` stays a
        // placeholder.
        if let Some(q) = v.chars().next().filter(|c| matches!(c, '"' | '\''))
            && closes_quote(&v[q.len_utf8()..], q).is_none()
        {
            quoted = Some(q);
            stack.pop();
            continue;
        }
        if is_quoted(v) {
            stack.pop();
            continue;
        }
        // A plain scalar may continue on the next, deeper-indented line (`REQUIRED` then
        // `by the provider` reads as one value): a marker ending the line is then text.
        let continued = continues(&lines, i, indent);
        // Outside a flow collection the marker counts only as the whole value
        // (`description: ticket:REQUIRED` and `description:REQUIRED` are text).
        if !v.starts_with(['{', '[']) {
            if v.trim() == REQUIRED && !continued {
                let path: Vec<String> = path_of(&stack);
                out.push((i + 1, path.join(".")));
            }
            stack.pop();
            continue;
        }
        let (mut rest, mut pos) = (code, 0);
        while let Some(p) = rest.find(REQUIRED) {
            let before = &code[..pos + p];
            let after = &rest[p + REQUIRED.len()..];
            let ends = placeholder_ends(after, in_flow(before))
                && !in_quotes(before)
                && !(after.trim().is_empty() && continued);
            // Outside a flow collection a colon inside a plain scalar (`ticket:REQUIRED`)
            // is text: the marker counts only as the whole value of this line's key.
            if ends
                && let Some(inner) = key_before(before)
                && (in_flow(before) || inner == unquoted(key))
            {
                let mut path: Vec<String> = path_of(&stack);
                // The flow collections opened inside the value before the marker.
                let value_start = code.len() - v.len();
                if before.len() > value_start {
                    let open = flow_walk_from(Vec::new(), &before[value_start..]).0;
                    path = flow_path(path, &open);
                }
                if inner != unquoted(key) {
                    path.push(inner.to_string());
                }
                out.push((i + 1, path.join(".")));
            }
            pos += p + REQUIRED.len();
            rest = after;
        }
        // A flow collection left open continues on the next lines under this key, a
        // quoted value left open in it as text to its close.
        let (open, open_quote) = flow_walk_from(Vec::new(), v);
        if !open.is_empty() {
            flow = open;
            flow_pops = true;
            quoted = open_quote;
        } else {
            stack.pop();
        }
    }
    out
}

/// Whether the plain scalar on line `i` (a key at `indent`) continues on the next line: a
/// deeper-indented line that is neither a comment, a list item nor a `key:` of its own.
fn continues(lines: &[&str], i: usize, indent: usize) -> bool {
    lines[i + 1..]
        .iter()
        .find(|l| !l.trim().is_empty())
        .is_some_and(|next| {
            let deeper = next.len() - next.trim_start().len() > indent;
            let body = next.trim_start();
            let is_key = body.split_once(':').is_some_and(|(k, v)| {
                !k.trim().is_empty() && !k.contains(' ') && (v.is_empty() || v.starts_with(' '))
            });
            // A line closing a flow collection (`}` under `site: { name: REQUIRED`) ends
            // the value before it.
            deeper
                && !body.starts_with('#')
                && !body.starts_with("- ")
                && !body.starts_with(['}', ']'])
                && !is_key
        })
}

/// Where `text` closes a quoted scalar opened with `q` (an unescaped `"`, or a `'` not
/// doubled): the byte offset just past the closing quote, `None` when it stays open.
fn closes_quote(text: &str, q: char) -> Option<usize> {
    let mut escaped = false;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if q == '"' {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                return Some(i + 1);
            }
        } else if c == '\'' {
            if chars.peek().is_some_and(|(_, n)| *n == '\'') {
                chars.next();
            } else {
                return Some(i + 1);
            }
        }
    }
    None
}

/// A mapping key as YAML reads it: the text inside its quotes, when it has them.
fn unquoted(key: &str) -> &str {
    let k = key.trim();
    if is_quoted(k) { &k[1..k.len() - 1] } else { k }
}

/// Whether a value is one quoted scalar, `"…"` or `'…'`.
fn is_quoted(value: &str) -> bool {
    let v = value.trim();
    v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
}

/// Whether the text before a placeholder leaves a flow map or list open, where a comma
/// separates entries; outside one, `REQUIRED, pending sign-off` is free text. Brackets
/// inside a quoted scalar (`"[x"`) are text, not structure.
pub(crate) fn in_flow(before: &str) -> bool {
    flow_state(before).0 > 0
}

/// Whether the text before a candidate leaves a quoted scalar open: the candidate is then
/// text inside it (`{ description: "Approval: REQUIRED, pending" }`).
pub(crate) fn in_quotes(before: &str) -> bool {
    flow_state(before).1.is_some()
}

/// The flow depth and the quote left open, if any, at the end of `before`.
fn flow_state(before: &str) -> (i32, Option<char>) {
    let (open, quote) = flow_walk_from(Vec::new(), before);
    (i32::try_from(open.len()).unwrap_or(i32::MAX), quote)
}

/// A flow collection open at some point of the text: a mapping with the key before its
/// `{` (none for a list item's own mapping), or a list with the items begun in it so far
/// and whether the current one has (text after a `,` begins the next).
#[derive(Clone, Debug)]
enum Open {
    Map(Option<String>),
    List { items: usize, begun: bool },
}

/// The path of a marker inside the collections `open`, under `base` (the keys on the
/// stack): each open mapping's key, and each open list's current item as an index on the
/// element before it (`siteControllers[1]`, `dpuSsh` for
/// `- { hostName: x, dpuSsh: { address: `).
fn flow_path(mut base: Vec<String>, open: &[Open]) -> Vec<String> {
    for o in open {
        match o {
            Open::Map(Some(k)) => base.push(k.clone()),
            Open::Map(None) => {}
            Open::List { items, begun } => {
                let i = if *begun { items - 1 } else { *items };
                match base.last_mut() {
                    Some(last) => {
                        let _ = write!(last, "[{i}]");
                    }
                    None => base.push(format!("[{i}]")),
                }
            }
        }
    }
    base
}

/// One walk over `before`, continuing from the collections `open` left open on earlier
/// text: the collections still open at its end, outermost first, and the quote left open.
fn flow_walk_from(mut open: Vec<Open>, before: &str) -> (Vec<Open>, Option<char>) {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    // The last character that is not white space: a quote opens a scalar only where a
    // value starts (`provider's site` holds an apostrophe, not a quote).
    let mut last: Option<char> = None;
    let mut chars = before.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match quote {
            // Inside double quotes a backslash escapes the next character, a quote included.
            Some('"') if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            // A doubled apostrophe inside single quotes is an escaped one, not the close.
            Some('\'') if c == '\'' && chars.peek().is_some_and(|(_, n)| *n == '\'') => {
                chars.next();
            }
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => {
                // Text of any kind begins an item of the innermost list, a nested
                // collection's opening bracket included.
                if !c.is_whitespace()
                    && !matches!(c, ',' | ']' | '}')
                    && let Some(Open::List { items, begun }) = open.last_mut()
                    && !*begun
                {
                    *begun = true;
                    *items += 1;
                }
                match c {
                    '"' | '\'' if matches!(last, None | Some(':' | '[' | '{' | ',' | '-')) => {
                        quote = Some(c);
                    }
                    '{' => open.push(Open::Map(key_before(&before[..i]).map(str::to_string))),
                    '[' => open.push(Open::List {
                        items: 0,
                        begun: false,
                    }),
                    '}' | ']' => {
                        open.pop();
                    }
                    ',' => {
                        if let Some(Open::List { begun, .. }) = open.last_mut() {
                            *begun = false;
                        }
                    }
                    _ => {}
                }
            }
        }
        if !c.is_whitespace() {
            last = Some(c);
        }
    }
    (open, quote)
}

/// Whether the key at `path` takes a whole sequence (`ntpServers: [a, b]`), read from the
/// template's sample value.
pub(crate) fn expects_sequence(path: &[&str]) -> bool {
    TEMPLATE.iter().any(|e| match e {
        Leaf {
            path: p, sample, ..
        } => *p == path && sample.starts_with('['),
        // A key inside a block: the sample body's line for it shows the shape.
        Block {
            path: p, sample, ..
        } => {
            path.len() == p.len() + 1
                && path[..p.len()] == **p
                && sample.lines().any(|l| {
                    l.strip_prefix(path[p.len()])
                        .and_then(|r| r.strip_prefix(':'))
                        .is_some_and(|v| v.trim_start().starts_with('['))
                })
        }
        _ => false,
    })
}

/// Where the trailing comment of `line` starts (the index of the space before its `#`, or
/// 0 for a line that is a comment), looking past `#` inside a quoted scalar
/// (`hostSerial: "RACK #01"`).
pub(crate) fn comment_start(line: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut last: Option<char> = None;
    let mut chars = line.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match quote {
            Some('"') => {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    quote = None;
                }
            }
            Some(_) => {
                // `''` inside a single-quoted scalar is one apostrophe, not its end.
                if c == '\'' {
                    if chars.peek().is_some_and(|(_, n)| *n == '\'') {
                        chars.next();
                    } else {
                        quote = None;
                    }
                }
            }
            None => match c {
                // A quote opens a scalar only where a value starts.
                '"' | '\'' if matches!(last, None | Some(':' | '[' | '{' | ',' | '-')) => {
                    quote = Some(c);
                }
                '#' if i == 0 => return Some(0),
                '#' if matches!(line.as_bytes()[i - 1], b' ' | b'\t') => {
                    return Some(i - 1);
                }
                _ => {}
            },
        }
        if !c.is_whitespace() {
            last = Some(c);
        }
    }
    None
}

/// Whether a value is a flow list of plain values (`[REQUIRED]`, `[10.1.1.1, 10.1.1.2]`),
/// one answer as a whole, and not a list of flow maps (`[ { start: 1, end: 2 } ]`).
pub(crate) fn is_plain_list(value: &str) -> bool {
    let v = value.trim_start();
    v.strip_prefix('[')
        .is_some_and(|rest| !rest.trim_start().starts_with('{'))
}

/// Whether the text after `REQUIRED` ends the value: the line, or the flow map or list
/// around it, where a comma ends an entry. `REQUIRED by the compliance team` is a value,
/// not a placeholder.
pub(crate) fn placeholder_ends(after: &str, in_flow: bool) -> bool {
    let rest = after.trim_start();
    // Outside a flow collection a `]` or `}` is text (`description: REQUIRED]`).
    rest.is_empty() || (in_flow && rest.starts_with([',', '}', ']']))
}

/// Whether the text before `REQUIRED` lets it begin a value: `NOT_REQUIRED` is a value
/// whose tail happens to spell the word.
pub(crate) fn placeholder_starts(before: &str) -> bool {
    !before
        .chars()
        .next_back()
        .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

/// The key a value belongs to: the last `key:` before it on the line, quoted or plain.
fn key_before(before: &str) -> Option<&str> {
    let trimmed = before.trim_end();
    let colon = trimmed.strip_suffix(':')?.trim_end();
    // A quoted key (`"name": REQUIRED`) reads back as the text inside the quotes.
    if let Some(q) = colon.chars().last().filter(|c| matches!(c, '"' | '\'')) {
        let inner = &colon[..colon.len() - q.len_utf8()];
        let start = inner.rfind(q)?;
        let key = &inner[start + q.len_utf8()..];
        return (!key.is_empty()).then_some(key);
    }
    // A plain key is set off from its value by `: ` (YAML); without the space
    // (`ticket:REQUIRED`) the colon is text inside one scalar.
    if trimmed.len() == before.len() {
        return None;
    }
    // Byte offsets: the delimiter found may be more than one byte wide.
    let start = colon
        .char_indices()
        .rev()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_' || *c == '-'))
        .map_or(0, |(p, c)| p + c.len_utf8());
    let key = &colon[start..];
    (!key.is_empty()).then_some(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sitedef::parse;

    const SAMPLE: &str = include_str!("../examples/site-def.yaml");

    /// Every key the template writes is one the parser accepts, with a value of the right
    /// type: the template filled with its own samples parses strictly, optional keys
    /// included.
    #[test]
    fn the_template_filled_with_its_samples_parses() {
        let sd = parse(SAMPLE).expect("sample parses");
        let text = render(None, &sd.decisions, Register::builtin(), true);
        let parsed = parse(&text).unwrap_or_else(|e| panic!("{e:#}\n{text}"));
        assert_eq!(parsed.hosts.site_controllers.len(), 1);
        assert!(parsed.fleet.is_some() && parsed.credentials.is_some());
    }

    /// The template carries every key the example has, so a provider misses nothing the
    /// example shows.
    #[test]
    fn the_template_names_every_key_of_the_example() {
        let example: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        let mut missing = Vec::new();
        for path in top_level_paths(&example) {
            // Known when a template entry's path covers it (the entry itself, or a key
            // inside a block) or when it is a mapping some entry sits in.
            let known = TEMPLATE.iter().any(|e| match e {
                Leaf { path: p, .. } | Block { path: p, .. } | Preset { path: p, .. } => {
                    let shorter = p.len().min(path.len());
                    p[..shorter] == path[..shorter]
                }
                Text(_) => false,
            });
            if !known && path != ["schemaVersion"] && path != ["results"] && path[0] != "decisions"
            {
                missing.push(path.join("."));
            }
        }
        assert!(missing.is_empty(), "{missing:?}");
    }

    /// Key paths of the mappings in a YAML tree, down to the leaves.
    fn top_level_paths(v: &Value) -> Vec<Vec<String>> {
        fn walk(v: &Value, prefix: &[String], out: &mut Vec<Vec<String>>) {
            if let Some(m) = v.as_mapping() {
                for (k, child) in m {
                    let mut p = prefix.to_vec();
                    p.push(k.as_str().unwrap_or_default().to_string());
                    out.push(p.clone());
                    walk(child, &p, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(v, &[], &mut out);
        out
    }

    /// A fresh template says REQUIRED where values are due, and `unfilled` finds each one
    /// by key.
    #[test]
    fn a_fresh_template_is_refused_until_filled() {
        let text = render(None, &IndexMap::new(), Register::builtin(), false);
        let found = unfilled(&text);
        let keys: Vec<&str> = found.iter().map(|(_, k)| k.as_str()).collect();
        for key in [
            "site.name",
            "network.datacenterAsn",
            "network.forgeServiceVipPrefix",
            "network.segments.admin.prefix",
            "network.serviceVips.dns",
            "hosts.siteControllers.hostName",
            "setup.env.NICO_IMAGE_REGISTRY",
            "setup.command",
            "network.serviceVips.dns",
            "network.serviceVips.ntp",
        ] {
            assert!(keys.contains(&key), "{key} not reported in {keys:?}");
        }
        // A commented placeholder is not a value.
        assert!(!keys.iter().any(|k| k.ends_with("description")), "{keys:?}");
        assert!(parse(&text).is_err(), "an unfilled template must not parse");
    }

    /// An existing site definition's values are carried into the fresh template, block
    /// values included, and the result parses to the same definition.
    #[test]
    fn an_existing_definition_is_carried_into_the_template() {
        let existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        let sd = parse(SAMPLE).expect("sample parses");
        let text = site_def(Some(&existing), &sd.decisions, Register::builtin());
        assert!(unfilled(&text).is_empty(), "{:?}", unfilled(&text));
        let carried = parse(&text).unwrap_or_else(|e| panic!("{e:#}\n{text}"));
        assert_eq!(carried.site.name, sd.site.name);
        assert_eq!(carried.hosts.site_controllers.len(), 3);
        assert_eq!(carried.network.bgp_asn_end, sd.network.bgp_asn_end);
        assert_eq!(carried.setup.env.len(), sd.setup.env.len());
        assert!(carried.network.fnn.is_some());
    }

    /// A site another tool deploys owes no setup.sh variable: a carried empty or absent
    /// `setup.env` gains no `REQUIRED` entry, and what it holds stays.
    #[test]
    fn another_deployers_site_is_not_asked_for_setup_sh_variables() {
        for env in ["{}", "{ KUBECONFIG: ~/.kube/site1 }"] {
            let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
            existing["setup"]["command"] = Value::String("make deploy".into());
            existing["setup"]["env"] = serde_yaml::from_str(env).unwrap();
            let decisions = crate::sitedef::decisions_of(&existing).unwrap();
            let text = site_def(Some(&existing), &decisions, Register::builtin());
            let found = unfilled(&text);
            assert!(
                !found.iter().any(|(_, k)| k.starts_with("setup.env")),
                "{env}: {found:?}\n{text}"
            );
            assert!(
                !text.contains("NICO_IMAGE_REGISTRY: REQUIRED"),
                "{env}: {text}"
            );
        }
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["setup"]["command"] = Value::String("make deploy".into());
        existing["setup"].as_mapping_mut().unwrap().remove("env");
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(
            !unfilled(&text)
                .iter()
                .any(|(_, k)| k.starts_with("setup.env")),
            "{text}"
        );
    }

    /// A key another key stands in for, or one the decisions say to leave out, is not
    /// asked for when a file is carried: a ranges pool gains no `prefix: REQUIRED`, an
    /// External DNS site no `unbound: REQUIRED`.
    #[test]
    fn carried_alternatives_and_omissions_are_not_asked_for() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["network"]["serviceVips"]
            .as_mapping_mut()
            .unwrap()
            .remove("unbound");
        existing["network"]["pools"]["dpuLoopback"] =
            serde_yaml::from_str("ranges: [{ start: 10.10.62.1, end: 10.10.62.200 }]").unwrap();
        existing["decisions"]["recursive-resolver-for-managed-machines"] =
            Value::String("External DNS".into());
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(unfilled(&text).is_empty(), "{:?}\n{text}", unfilled(&text));
        assert!(!text.contains("unbound: REQUIRED"), "{text}");
        assert!(!text.contains("prefix: REQUIRED"), "{text}");
    }

    /// An empty mapping in a carried file gains the block's keys as a mapping body, not as
    /// `{}` followed by keys YAML cannot attach to it.
    #[test]
    fn an_empty_carried_block_is_refilled_as_a_mapping() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["network"]["serviceVips"] = Value::Mapping(serde_yaml::Mapping::new());
        let sd = parse(SAMPLE).expect("sample parses");
        let text = site_def(Some(&existing), &sd.decisions, Register::builtin());
        let reread: Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!(
            reread["network"]["serviceVips"]["api"].as_str(),
            Some("REQUIRED"),
            "{text}"
        );
        assert!(!text.contains("serviceVips: {}"), "{text}");
    }

    /// A fresh VIP block for an External DNS site omits `unbound`, as a carried one does.
    #[test]
    fn a_fresh_vip_block_omits_unbound_for_external_dns() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["network"]
            .as_mapping_mut()
            .unwrap()
            .remove("serviceVips");
        existing["decisions"]["recursive-resolver-for-managed-machines"] =
            Value::String("External DNS".into());
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(text.contains("\n    api: REQUIRED\n"), "{text}");
        assert!(!text.contains("unbound: REQUIRED"), "{text}");
    }

    /// A decision id the register does not know is written as a YAML key that reads back,
    /// quoted when plain text would not (`# resolver` unquoted is a comment).
    #[test]
    fn an_unknown_decision_id_is_a_yaml_key() {
        let sd = parse(SAMPLE).expect("sample parses");
        let mut decisions = sd.decisions;
        decisions.insert(
            "# resolver".to_string(),
            crate::sitedef::DecisionValue::One("Maybe".to_string()),
        );
        let text = site_def(None, &decisions, Register::builtin());
        let reread: Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!(
            reread["decisions"]["# resolver"].as_str(),
            Some("Maybe"),
            "{text}"
        );
    }

    /// Placeholder-like text inside a quoted value is the author's text, not an unfilled key;
    /// a closing bracket outside a flow collection is text too; a quoted key is still a key.
    #[test]
    fn a_quoted_value_is_not_a_placeholder() {
        let found = unfilled(
            "site:\n  name: dc1\n  description: \"Approval: REQUIRED]\"\n  owner: REQUIRED\n",
        );
        let keys: Vec<String> = found.into_iter().map(|(_, k)| k).collect();
        assert_eq!(keys, vec!["site.owner".to_string()]);
        let found = unfilled("site:\n  description: REQUIRED]\n  \"name\": REQUIRED\n");
        let keys: Vec<String> = found.into_iter().map(|(_, k)| k).collect();
        assert_eq!(keys, vec!["site.name".to_string()]);
    }

    /// A flow list spanning lines keeps its key: a bare marker on a continuation line is the
    /// list's placeholder; a colon inside a plain scalar is text, not a key.
    #[test]
    fn multiline_flow_lists_and_colons_in_scalars() {
        let found = unfilled(
            "network:\n  serviceVips:\n    dns: [\n      REQUIRED\n    ]\n    ntp: [10.0.0.1]\n",
        );
        assert_eq!(found, vec![(4, "network.serviceVips.dns".to_string())]);
        let found = unfilled("site:\n  description: ticket:REQUIRED\n  name: REQUIRED\n");
        assert_eq!(found, vec![(3, "site.name".to_string())]);
        let found = unfilled("site:\n  description: description:REQUIRED\n  name: REQUIRED\n");
        assert_eq!(found, vec![(3, "site.name".to_string())]);
        // A line closing both a quoted value and its flow mapping closes the mapping too.
        let found = unfilled(
            "setup: {command: \"make\n  deploy\"}\nsite:\n  description: |-\n    owner: REQUIRED\n  name: REQUIRED\n",
        );
        assert_eq!(found, vec![(6, "site.name".to_string())]);
    }

    /// A flow mapping spanning lines keeps its key: a marker on a continuation line is that
    /// key's entry; an escaped quote inside a quoted flow value is text, and so is a quoted
    /// value running over lines, up to its close.
    #[test]
    fn flow_mappings_across_lines_and_escaped_quotes() {
        let found = unfilled("site: {\n  name: REQUIRED,\n  datacenter: dc1\n}\nowner: REQUIRED\n");
        assert_eq!(
            found,
            vec![(2, "site.name".to_string()), (5, "owner".to_string())]
        );
        let found = unfilled(
            "site: {\n  name: site1,\n  description: \"Approval checklist\n    owner: REQUIRED, pending review\",\n  datacenter: REQUIRED\n}\n",
        );
        assert_eq!(found, vec![(5, "site.datacenter".to_string())]);
        let found = unfilled(
            "site: { name: site1, description: \"Approval \\\"quoted: REQUIRED, pending\" }\n",
        );
        assert!(found.is_empty(), "{found:?}");
    }

    /// An older file's explicit `serviceVips: null` is an absent block: the refresh writes
    /// the fields to fill in, not `null`.
    #[test]
    fn a_null_block_is_refilled() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["network"]["serviceVips"] = Value::Null;
        let sd = parse(SAMPLE).expect("sample parses");
        let text = site_def(Some(&existing), &sd.decisions, Register::builtin());
        assert!(text.contains("\n    api: REQUIRED\n"), "{text}");
        assert!(!text.contains("serviceVips: null"), "{text}");
    }

    /// A refreshed block whose added lines are all comments keeps `{}`: comments give a
    /// mapping no member.
    #[test]
    fn comment_only_additions_keep_the_empty_mapping() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["network"]["asnLayout"] = Value::Mapping(serde_yaml::Mapping::new());
        let sd = parse(SAMPLE).expect("sample parses");
        let text = site_def(Some(&existing), &sd.decisions, Register::builtin());
        let reread: Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert!(
            reread["network"]["asnLayout"].as_mapping().is_some(),
            "{text}"
        );
    }

    /// A `setup.env` placeholder is not a value the command supplies: the refreshed file
    /// keeps asking for it.
    #[test]
    fn a_setup_env_placeholder_stays_asked_for() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["setup"]["env"]["NICO_IMAGE_REGISTRY"] = Value::String(REQUIRED.into());
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(
            unfilled(&text)
                .iter()
                .any(|(_, k)| k == "setup.env.NICO_IMAGE_REGISTRY"),
            "{text}"
        );
    }

    /// An explicitly empty controller list stays one: the refreshed file reads it back as
    /// an empty list, not as null (which the next refresh would take as absent).
    #[test]
    fn an_empty_controller_list_stays_an_empty_list() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["hosts"]["siteControllers"] = Value::Sequence(Vec::new());
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        let reread: Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert!(
            reread["hosts"]["siteControllers"]
                .as_sequence()
                .is_some_and(Vec::is_empty),
            "{text}"
        );
    }

    /// A live `unbound: REQUIRED` left from before a switch to External DNS is dropped
    /// with the switch, as a fresh block omits it; a supplied VIP stays for validation.
    #[test]
    fn a_stale_unbound_prompt_is_dropped_for_external_dns() {
        for (value, kept) in [("REQUIRED", false), ("10.10.126.202", true)] {
            let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
            existing["network"]["serviceVips"]["unbound"] = Value::String(value.into());
            existing["decisions"]["recursive-resolver-for-managed-machines"] =
                Value::String("External DNS".into());
            let decisions = crate::sitedef::decisions_of(&existing).unwrap();
            let text = site_def(Some(&existing), &decisions, Register::builtin());
            assert_eq!(
                text.contains(&format!("unbound: {value}")),
                kept,
                "{value}: {text}"
            );
        }
    }

    /// Flow list items are indexed like block items, on one line or over several: a quoted
    /// `"REQUIRED"` in one item is not made live by a placeholder in another, and a plain
    /// flow list stays one placeholder of its key.
    #[test]
    fn flow_list_items_keep_their_own_markers() {
        let text = "hosts:\n  siteControllers: [{hostName: sc1, hostSerial: \"REQUIRED\"}, {hostName: sc2, hostSerial: REQUIRED}]\n";
        assert_eq!(
            scan(text),
            vec![(2, "hosts.siteControllers[1].hostSerial".to_string())]
        );
        let v = carried(text).unwrap();
        assert!(matches!(
            &v["hosts"]["siteControllers"][0]["hostSerial"],
            Value::Tagged(_)
        ));
        assert_eq!(
            v["hosts"]["siteControllers"][1]["hostSerial"],
            Value::String(REQUIRED.into())
        );
        let multi = "hosts:\n  siteControllers: [\n    {hostName: sc1, hostSerial: \"REQUIRED\"},\n    {hostName: sc2,\n     hostSerial: REQUIRED}\n  ]\n  dns: [REQUIRED, REQUIRED]\n";
        assert_eq!(
            scan(multi),
            vec![
                (5, "hosts.siteControllers[1].hostSerial".to_string()),
                (7, "hosts.dns".to_string())
            ]
        );
        let v = carried(multi).unwrap();
        assert!(matches!(
            &v["hosts"]["siteControllers"][0]["hostSerial"],
            Value::Tagged(_)
        ));
        assert_eq!(v["hosts"]["dns"][1], Value::String(REQUIRED.into()));
    }

    /// A flow mapping opening on the list item's own line (`- {`, or `- { hostName: x,`)
    /// owns the lines until it closes, and the next item is read under the same key.
    #[test]
    fn a_flow_mapping_opening_on_the_item_line_is_read() {
        let text = "hosts:\n  siteControllers:\n    - {\n      hostName: REQUIRED,\n      hostSerial: x }\n    - { hostName: sc2,\n        hostSerial: REQUIRED }\n";
        assert_eq!(
            scan(text),
            vec![
                (4, "hosts.siteControllers[0].hostName".to_string()),
                (7, "hosts.siteControllers[1].hostSerial".to_string())
            ]
        );
        assert_eq!(
            unfilled(text),
            vec![
                (4, "hosts.siteControllers.hostName".to_string()),
                (7, "hosts.siteControllers.hostSerial".to_string())
            ]
        );
    }

    /// A command resolving a variable from `setup.env` supplies it as the gate reads it:
    /// no `REQUIRED` for a value the command already provides.
    #[test]
    fn a_command_resolving_setup_env_supplies_the_variable() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        let env = existing["setup"]["env"].as_mapping_mut().unwrap();
        env.remove("NICO_CORE_IMAGE_TAG");
        env.insert(
            Value::String("CORE_TAG".into()),
            Value::String("v2.0.10".into()),
        );
        let command = existing["setup"]["command"].as_str().unwrap().to_string();
        existing["setup"]["command"] =
            Value::String(format!("NICO_CORE_IMAGE_TAG=\"$CORE_TAG\" {command}"));
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(!text.contains("NICO_CORE_IMAGE_TAG: REQUIRED"), "{text}");
    }

    /// A plain scalar continued on a deeper line is one value (`REQUIRED by the provider`);
    /// a bare `- REQUIRED` item is its list's placeholder, as the block form of `[REQUIRED]`.
    #[test]
    fn continuation_lines_and_block_list_markers() {
        let found =
            unfilled("site:\n  description: REQUIRED\n    by the provider\n  name: REQUIRED\n");
        assert_eq!(found, vec![(4, "site.name".to_string())]);
        let found =
            unfilled("network:\n  serviceVips:\n    dns:\n    - REQUIRED\n    ntp: [10.0.0.1]\n");
        assert_eq!(found, vec![(4, "network.serviceVips.dns".to_string())]);
    }

    /// A tab before an inline comment separates it as a space does; placeholder-like text
    /// inside a quoted flow value is text, while a real placeholder in the map is found.
    #[test]
    fn tabs_before_comments_and_quoted_flow_values() {
        let found = unfilled("site:\n  name: REQUIRED\t# the site\n");
        assert_eq!(found, vec![(2, "site.name".to_string())]);
        let found =
            unfilled("site: { name: site1, description: \"Approval: REQUIRED, pending\" }\n");
        assert!(found.is_empty(), "{found:?}");
        let found = unfilled("site: { name: REQUIRED, description: \"x\" }\n");
        assert_eq!(found, vec![(1, "site.name".to_string())]);
    }

    /// A quoted scalar spanning lines is text to its closing quote: a continuation line
    /// reading `owner: REQUIRED` is part of the description, the real key after it is not.
    #[test]
    fn a_multiline_quoted_value_is_text_to_its_closing_quote() {
        let found = unfilled(
            "site:\n  description: \"a long\n    owner: REQUIRED\n    text\"\n  owner: REQUIRED\n",
        );
        assert_eq!(found, vec![(5, "site.owner".to_string())]);
        let found =
            unfilled("site:\n  description: 'it''s\n    owner: REQUIRED'\n  name: REQUIRED\n");
        assert_eq!(found, vec![(4, "site.name".to_string())]);
    }

    /// A variable the command sets inline is supplied as the gate reads it, so a refreshed
    /// template does not ask `setup.env` for it.
    #[test]
    fn a_variable_the_command_sets_is_not_asked_for() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["setup"]["env"]
            .as_mapping_mut()
            .unwrap()
            .remove("NICO_CORE_IMAGE_TAG");
        let command = existing["setup"]["command"].as_str().unwrap().to_string();
        existing["setup"]["command"] =
            Value::String(format!("NICO_CORE_IMAGE_TAG=v2.0.10 {command}"));
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(!text.contains("NICO_CORE_IMAGE_TAG: REQUIRED"), "{text}");
        assert!(unfilled(&text).is_empty(), "{:?}", unfilled(&text));
    }

    /// The resolver decision is read as the gate reads it, so any accepted spelling of
    /// `External DNS` keeps `unbound` out of a carried VIP block.
    #[test]
    fn an_accepted_spelling_of_external_dns_omits_unbound() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["network"]["serviceVips"]
            .as_mapping_mut()
            .unwrap()
            .remove("unbound");
        existing["decisions"]["recursive-resolver-for-managed-machines"] =
            Value::String("external dns".into());
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(!text.contains("unbound: REQUIRED"), "{text}");
    }

    /// An older file's `dns0`/`dns1` become today's `dns` list, in order, so the refreshed
    /// file parses once filled instead of carrying keys the schema refuses.
    #[test]
    fn legacy_dns_keys_are_carried_as_the_dns_list() {
        let legacy = SAMPLE.replace(
            "    dns: [10.10.126.195, 10.10.126.196]\n",
            "    dns0: 10.10.126.195\n    dns1: 10.10.126.196\n",
        );
        assert_ne!(legacy, SAMPLE);
        let existing: Value = serde_yaml::from_str(&legacy).expect("yaml");
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(
            text.contains("\n    dns:\n    - 10.10.126.195\n    - 10.10.126.196\n")
                || text.contains("dns: [10.10.126.195, 10.10.126.196]"),
            "{text}"
        );
        assert!(
            !text.contains("dns0") && !text.contains("dns: REQUIRED"),
            "{text}"
        );
        parse(&text).unwrap_or_else(|e| panic!("{e:#}\n{text}"));
    }

    /// A key the schema gained after a file was written is shown as `REQUIRED` beside the
    /// carried values of its block, so the refreshed template names what to add.
    #[test]
    fn a_missing_required_key_of_a_carried_block_is_shown_as_required() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        let vips = existing["network"]["serviceVips"]
            .as_mapping_mut()
            .expect("serviceVips is a mapping");
        assert!(vips.remove("ntp").is_some());
        let sd = parse(SAMPLE).expect("sample parses");
        let text = site_def(Some(&existing), &sd.decisions, Register::builtin());
        assert!(text.contains("\n    api: 10.10.126.208\n"), "{text}");
        assert!(
            text.lines()
                .any(|l| l.starts_with("    ntp: ") && l.contains("REQUIRED")),
            "{text}"
        );
        let found: Vec<String> = unfilled(&text).into_iter().map(|(_, k)| k).collect();
        assert_eq!(found, vec!["network.serviceVips.ntp".to_string()], "{text}");
    }

    /// Re-templating a file that does not parse yet (a template still carrying
    /// `REQUIRED`) keeps the decisions it states: the output carries the non-default
    /// decision and the unfilled placeholder alike, as `--template <file>` writes it.
    #[test]
    fn re_templating_an_unfilled_file_keeps_its_decisions() {
        let text = "schemaVersion: 1\nsite: { name: REQUIRED }\nresults: ./audit/site1\ndecisions:\n  build-host: No\n  not-a-decision: Maybe\n";
        assert!(parse(text).is_err());
        let value: Value = serde_yaml::from_str(text).unwrap();
        let decisions = crate::sitedef::decisions_of(&value).unwrap();
        let out = site_def(Some(&value), &decisions, Register::builtin());
        // The site's own results path is kept, not reset to the default.
        assert!(
            out.lines().any(|l| l.starts_with("results: ./audit/site1")),
            "{out}"
        );
        // A decision the register does not know is kept and named, not dropped.
        assert!(
            out.contains("  not-a-decision: Maybe   # not an entry of the register"),
            "{out}"
        );
        let kept: Value = serde_yaml::from_str(&out).unwrap();
        let kept = crate::sitedef::decisions_of(&kept).unwrap();
        assert_eq!(
            kept.get("build-host").map(DecisionValue::values),
            Some(vec!["No".to_string()]),
            "{out}"
        );
        let found = unfilled(&out);
        assert!(found.iter().any(|(_, k)| k == "site.name"), "{found:?}");
    }

    /// A file from an older schema lacks keys and register entries the template has; the
    /// example mentions every one, and the keys it omits are the optional ones.
    #[test]
    fn unmentioned_and_assumed_read_the_example() {
        let reg = Register::builtin();
        let text = include_str!("../examples/site-def.yaml");
        let value: Value = serde_yaml::from_str(text).unwrap();
        let sd = parse(text).unwrap();
        let lacking = unmentioned(text, &value, reg);
        // The example omits some optional keys without a comment and pins or comments only
        // a few register entries; the rest is what an older file looks like for the
        // entries added since. Every required key is there.
        for (dotted, required) in schema_keys() {
            assert!(
                !required || !lacking.contains(&dotted),
                "{dotted} required and unmentioned"
            );
        }
        assert!(
            lacking.contains(&"network.asnLayout".to_string()),
            "{lacking:?}"
        );
        assert!(lacking.contains(&"decisions.api-listen-mode".to_string()));
        assert!(
            unmentioned_to_ask(text, &value, &sd.decisions, reg).is_empty(),
            "a complete file that omits only optional keys and derived decisions asks nothing"
        );
        let fresh = render(None, &IndexMap::new(), reg, false);
        let fresh_value: Value = serde_yaml::from_str(&fresh.replace("REQUIRED", "x")).unwrap();
        assert!(
            unmentioned(&fresh, &fresh_value, reg).is_empty(),
            "the template mentions everything"
        );
        let a = assumed(&value, &sd.decisions, reg);
        assert_eq!(
            a.optional_absent,
            vec![
                "network.asnLayout".to_string(),
                "network.forgeServiceVipPrefixV6".to_string(),
                "network.denyPrefixes".to_string()
            ],
            "the example omits these three optional keys"
        );
        assert!(!a.optional_absent.iter().any(|k| k == "site.name"));
        assert!(
            a.implied
                .iter()
                .any(|(id, by)| id == "external-registry-access" && by == "staging-host"),
            "{:?}",
            a.implied
        );
        let shown = a.text(80);
        assert!(shown.starts_with("Assumed, not failures:\n"), "{shown}");
        assert!(shown.lines().all(|l| l.chars().count() <= 80), "{shown}");
        assert!(
            shown.contains(
                "\n  Stated decisions left to the rules (1):\n    external-registry-access (by staging-host)\n"
            ),
            "{shown}"
        );
    }

    /// A multiline string carried into the template reads back as the same value.
    #[test]
    fn multiline_strings_are_carried_on_one_line() {
        let v = Value::String("first line\n  second \"quoted\"\ttabbed".to_string());
        let shown = scalar(&v);
        assert!(!shown.contains('\n'), "{shown}");
        let back: Value = serde_yaml::from_str(&shown).unwrap();
        assert_eq!(back, v);
        let existing: Value =
            serde_yaml::from_str("site:\n  name: s1\n  description: |\n    two\n    lines\n")
                .unwrap();
        let text = render(
            Some(&existing),
            &IndexMap::new(),
            Register::builtin(),
            false,
        );
        let line = text
            .lines()
            .find(|l| l.trim_start().starts_with("description:"))
            .unwrap();
        assert!(
            line.contains("\"two\\nlines\\n\"") || line.contains("\"two\\nlines\""),
            "{line}"
        );
        let parsed: Value = serde_yaml::from_str(&text.replace("REQUIRED", "x")).unwrap();
        assert_eq!(parsed["site"]["description"].as_str(), Some("two\nlines\n"));
    }

    /// Placeholders are read in values, flow maps and lists, not in comments, block-scalar
    /// text or a value that merely begins with the word; a multibyte key does not break the
    /// scan.
    #[test]
    fn unfilled_reads_flow_maps_and_list_items() {
        let text = "a:\n  b: { prefix: REQUIRED, gateway: 1.2.3.4 }\n  c:\n    - name: REQUIRED   # REQUIRED in a comment\n    - { name: x, bmc: REQUIRED }\n  # d: REQUIRED\n  e: REQUIRED_NOT\n  f: REQUIRED by the compliance team\n  g: { h: REQUIRED , i: 1 }\n  j: [REQUIRED, REQUIRED]\n  k: [ { s: REQUIRED, e: REQUIRED } ]\n  l: { m: \"x #1\", n: REQUIRED }\n  h: |\n    Approval: REQUIRED\n\n    second: REQUIRED\n  i: REQUIRED\n  ⚠: REQUIRED\n  m: REQUIRED, pending sign-off\n  p: { q: \"]\", r: REQUIRED, s: 1 }\n";
        let found = unfilled(text);
        assert_eq!(
            found,
            vec![
                (2, "a.b.prefix".to_string()),
                (4, "a.c.name".to_string()),
                (5, "a.c.bmc".to_string()),
                (9, "a.g.h".to_string()),
                (10, "a.j".to_string()),
                (11, "a.k.s".to_string()),
                (11, "a.k.e".to_string()),
                (12, "a.l.n".to_string()),
                (17, "a.i".to_string()),
                (18, "a.⚠".to_string()),
                (20, "a.p.r".to_string())
            ]
        );
    }

    /// `''` inside a single-quoted scalar is an apostrophe, not the closing quote: the `#`
    /// after it is text, and the scan is outside the scalar for the lines that follow.
    #[test]
    fn a_doubled_apostrophe_does_not_close_a_single_quoted_scalar() {
        assert_eq!(comment_start("hostSerial: 'RACK ''A'' #01'"), None);
        assert_eq!(comment_start("hostSerial: 'RACK ''A''' # note"), Some(24));
        let text = "a:\n  s: 'RACK ''A'' #01'\n  t: REQUIRED\n";
        assert_eq!(unfilled(text), vec![(3, "a.t".to_string())]);
    }

    /// Inside a flow collection a plain key is set off by `: `, so `ticket:REQUIRED` is one
    /// scalar; an apostrophe inside a value opens no quote, so a marker after it counts.
    #[test]
    fn flow_scalars_with_colons_and_apostrophes() {
        let text = "a:\n  b: { description: ticket:REQUIRED, c: REQUIRED }\n  d: { note: provider's site, e: REQUIRED }\n  f: { g: 'it''s', h: REQUIRED }\n  i: { j: 'it''s k: REQUIRED, pending', l: REQUIRED }\n  m: {\n# n: REQUIRED,\n    o: 1 }\n";
        assert_eq!(
            unfilled(text),
            vec![
                (2, "a.b.c".to_string()),
                (3, "a.d.e".to_string()),
                (4, "a.f.h".to_string()),
                (5, "a.i.l".to_string())
            ]
        );
    }

    /// A flow mapping whose closing brace sits on the next line still ends the value
    /// before it: `name: REQUIRED` there is a placeholder, not text continued by `}`.
    #[test]
    fn a_closing_brace_line_ends_the_placeholder() {
        assert_eq!(
            unfilled("site: { name: REQUIRED\n  }\n"),
            vec![(1, "site.name".to_string())]
        );
        assert!(unfilled("site:\n  name: REQUIRED\n    by the provider\n").is_empty());
    }

    /// A carried controller entry gains the required keys it lacks, as a carried mapping
    /// does; its values stay, and the optional members stay comments.
    #[test]
    fn carried_controller_entries_gain_their_missing_keys() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["hosts"]["siteControllers"][0]
            .as_mapping_mut()
            .unwrap()
            .remove("hostSerial");
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert_eq!(
            unfilled(&text),
            vec![(
                text.lines()
                    .position(|l| l.trim() == "hostSerial: REQUIRED")
                    .expect("asked for")
                    + 1,
                "hosts.siteControllers.hostSerial".to_string()
            )],
            "{text}"
        );
        assert!(!text.contains("\n      dpuBmc: REQUIRED"), "{text}");
        let reread: Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!(
            reread["hosts"]["siteControllers"][0]["hostName"],
            existing["hosts"]["siteControllers"][0]["hostName"]
        );
    }

    /// A carried `controlPlaneOob` is a list like `siteControllers`: each entry gains the key it
    /// lacks.
    #[test]
    fn carried_oob_segments_gain_their_missing_keys() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["network"]["segments"]["controlPlaneOob"] = serde_yaml::from_str(
            "[{ prefix: 10.10.248.48/28, gateway: 10.10.248.62 }, { prefix: 10.10.249.48/28, gateway: 10.10.249.62, mtu: 1500 }]",
        )
        .unwrap();
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        let from = text.find("controlPlaneOob:").unwrap();
        let end = text[from..].find("managedHostBmc:").unwrap();
        let block: Vec<&str> = text[from..from + end].lines().skip(1).collect();
        assert_eq!(
            block.join("\n").trim_end(),
            "      - prefix: 10.10.248.48/28\n        gateway: 10.10.248.62\n        mtu: REQUIRED\n      - prefix: 10.10.249.48/28\n        gateway: 10.10.249.62\n        mtu: 1500"
        );
    }

    /// An empty controller entry gaining its keys is one block mapping, not `{}` with
    /// members after it.
    #[test]
    fn an_empty_carried_controller_entry_is_refilled_as_a_mapping() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["hosts"]["siteControllers"] =
            Value::Sequence(vec![Value::Mapping(serde_yaml::Mapping::new())]);
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        let reread: Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!(
            reread["hosts"]["siteControllers"][0]["hostName"],
            Value::String(REQUIRED.into()),
            "{text}"
        );
        assert!(!text.contains("- {}"), "{text}");
    }

    /// A carried `setup.env` placeholder the deployer does not need is dropped as a fresh
    /// one would be; a supplied value stays.
    #[test]
    fn carried_setup_prompts_follow_the_deployer() {
        let fresh = render(None, &IndexMap::new(), Register::builtin(), false);
        let mut existing = carried(&fresh).unwrap();
        existing["setup"]["command"] = Value::String("make deploy".into());
        existing["setup"]["env"]["KUBECONFIG"] = Value::String("~/.kube/site1".into());
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(
            !unfilled(&text)
                .iter()
                .any(|(_, k)| k.starts_with("setup.env")),
            "{text}"
        );
        assert!(text.contains("KUBECONFIG: ~/.kube/site1"), "{text}");
    }

    /// The markers of one list item are told from another's, and a flow key nested in an
    /// item is part of the marker's path: the refresh quotes only what was quoted.
    #[test]
    fn carried_markers_are_matched_per_item_and_by_nested_key() {
        let text = "hosts:\n  siteControllers:\n    - hostName: sc1\n      hostSerial: \"REQUIRED\"\n    - hostName: sc2\n      hostSerial: REQUIRED\n    - { hostName: sc3, dpuSsh: { address: REQUIRED, user: ubuntu } }\n";
        assert_eq!(
            scan(text),
            vec![
                (6, "hosts.siteControllers[1].hostSerial".to_string()),
                (7, "hosts.siteControllers[2].dpuSsh.address".to_string())
            ]
        );
        assert_eq!(
            unfilled(text),
            vec![
                (6, "hosts.siteControllers.hostSerial".to_string()),
                (7, "hosts.siteControllers.dpuSsh.address".to_string())
            ]
        );
        let existing = carried(text).unwrap();
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let out = site_def(Some(&existing), &decisions, Register::builtin());
        // The second and third items still ask for `hostSerial` (the third never had
        // one); the first keeps its quoted value.
        let found = unfilled(&out);
        assert_eq!(
            found
                .iter()
                .filter(|(_, k)| k == "hosts.siteControllers.hostSerial")
                .count(),
            2,
            "{out}"
        );
        assert!(
            found
                .iter()
                .any(|(_, k)| k == "hosts.siteControllers.dpuSsh.address"),
            "{out}"
        );
        let reread: Value = serde_yaml::from_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
        assert_eq!(
            reread["hosts"]["siteControllers"][0]["hostSerial"],
            Value::String(REQUIRED.into())
        );
    }

    /// An authored string holding the renderer's own tag text is carried as written.
    #[test]
    fn an_authored_string_with_the_tag_text_is_kept() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["setup"]["env"]["NOTE"] = Value::String("before !quoted REQUIRED after".into());
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        let reread: Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!(
            reread["setup"]["env"]["NOTE"],
            Value::String("before !quoted REQUIRED after".into()),
            "{text}"
        );
    }

    /// A value that is the placeholder's text in quotes is a value: the refresh keeps the
    /// quotes, so the file does not gain a live placeholder.
    #[test]
    fn a_quoted_placeholder_text_stays_a_value() {
        let existing = carried(
            "site:\n  name: REQUIRED\n  description: \"REQUIRED\"\nnetwork:\n  serviceVips: { api: \"REQUIRED\", dhcp: REQUIRED }\n",
        )
        .unwrap();
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(text.contains("description: \"REQUIRED\""), "{text}");
        assert!(text.contains("api: \"REQUIRED\""), "{text}");
        let found = unfilled(&text);
        assert!(found.iter().any(|(_, k)| k == "site.name"), "{found:?}");
        assert!(
            found.iter().any(|(_, k)| k == "network.serviceVips.dhcp"),
            "{found:?}"
        );
        assert!(
            !found.iter().any(|(_, k)| k == "site.description"),
            "{found:?}"
        );
        assert!(
            !found.iter().any(|(_, k)| k == "network.serviceVips.api"),
            "{found:?}"
        );
        let reread: Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!(
            reread["site"]["description"],
            Value::String("REQUIRED".into())
        );
    }

    /// `unbound` is asked for as a comment while the resolver decision is open, live once
    /// the built-in resolver is pinned, and not at all with External DNS.
    #[test]
    fn the_unbound_vip_follows_the_resolver_decision() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["network"]["serviceVips"]
            .as_mapping_mut()
            .unwrap()
            .remove("unbound");
        existing["decisions"]
            .as_mapping_mut()
            .unwrap()
            .remove("recursive-resolver-for-managed-machines");
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(text.contains("    # unbound: REQUIRED"), "{text}");
        assert!(unfilled(&text).is_empty(), "{:?}", unfilled(&text));
        let fresh = render(None, &IndexMap::new(), Register::builtin(), false);
        assert!(fresh.contains("    # unbound: REQUIRED"), "{fresh}");
        existing["decisions"]["recursive-resolver-for-managed-machines"] =
            Value::String("Built-in unbound".into());
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(text.contains("\n    unbound: REQUIRED"), "{text}");
    }

    /// A `setup.command` still `REQUIRED` is no deployer choice: the setup.sh variables are
    /// still asked for; a command another tool runs leaves them out.
    #[test]
    fn an_unfilled_command_keeps_the_setup_env_prompts() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["setup"]["command"] = Value::String("REQUIRED".into());
        existing["setup"].as_mapping_mut().unwrap().remove("env");
        let decisions = crate::sitedef::decisions_of(&existing).unwrap();
        let asked = |text: &str| {
            unfilled(text)
                .iter()
                .any(|(_, k)| k == "setup.env.NICO_IMAGE_REGISTRY")
        };
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(asked(&text), "{text}");
        existing["setup"]["command"] = Value::String("make deploy".into());
        let text = site_def(Some(&existing), &decisions, Register::builtin());
        assert!(!asked(&text), "{text}");
    }

    /// Optional members of an optional block (`probeHosts`, `fleet.dpu`) are carried as
    /// comments: a refresh of a file without them adds no live `REQUIRED`.
    #[test]
    fn optional_block_members_are_not_added_live() {
        let mut existing: Value = serde_yaml::from_str(SAMPLE).expect("sample is yaml");
        existing["hosts"]["probeHosts"] = serde_yaml::from_str("admin: 10.10.60.250").unwrap();
        existing["fleet"] =
            serde_yaml::from_str("hosts: [{ model: X, gpu: H100, count: 4 }]").unwrap();
        let sd = parse(SAMPLE).expect("sample parses");
        let text = site_def(Some(&existing), &sd.decisions, Register::builtin());
        let found = unfilled(&text);
        assert!(
            !found
                .iter()
                .any(|(_, k)| k.starts_with("hosts.probeHosts") || k.starts_with("fleet.")),
            "{found:?}\n{text}"
        );
        assert!(text.contains("# hostInband:   # optional"), "{text}");
        assert!(text.contains("# dpu: { model: REQUIRED"), "{text}");
        let reread: Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!(
            reread["hosts"]["probeHosts"]["admin"],
            existing["hosts"]["probeHosts"]["admin"]
        );
    }

    /// A list written at its key's own indentation (`siteControllers:` then `- hostName:`)
    /// stays inside that key; a mapping key at that indentation is a sibling.
    #[test]
    fn list_items_at_their_keys_indentation_stay_inside_the_key() {
        let text = "hosts:\n  siteControllers:\n  - hostName: REQUIRED\n  - { hostName: x, bmc: REQUIRED }\n  jumphost: REQUIRED\n";
        assert_eq!(
            unfilled(text),
            vec![
                (3, "hosts.siteControllers.hostName".to_string()),
                (4, "hosts.siteControllers.bmc".to_string()),
                (5, "hosts.jumphost".to_string())
            ]
        );
    }
}
