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

//! `nico-pre-config`: the collaterals against each other and against the site definition, from a laptop.

use std::net::IpAddr;

use ipnet::IpNet;

use crate::collaterals;
use crate::harness::{Check, Ctx, Outcome};
use crate::setup_cmd::{Resolved, SetupCommand};

pub(crate) const CHECKS: &[Check] = &[
    Check {
        id: "config.collaterals.present",
        expected: "every collateral the site definition names exists",
        detail: "Reads: every path under `collaterals`, resolved against the site definition's \
                 directory; the `dpu-in-the-site-controllers` decision. Reads no file contents. \
                 `metallbConfig` may be a kustomize directory, as `setup.sh --metallb-config` \
                 accepts: a directory holding a `kustomization.yaml`.\n\
                 Pass: every named path exists; observed `7 files present`.\n\
                 Warn: `cpDpuSiteYaml` named while the site controllers carry no DPU; fix: drop \
                 it or correct the decision. `expectedMachines` named but not present yet: it is \
                 read from step 7, so before then its absence is a warning, not a failure. Both \
                 warnings share one row.\n\
                 Fail: `cpDpuSiteYaml` absent while the decision is a DPU, or any named path \
                 missing; observed names the key and the path (`coreValues: \
                 ./helm-prereqs/values/nico-core.yaml`); fix: correct the path or put the file \
                 there.\n\
                 Skip: never.\n\
                 Test: the example site-def against a directory of empty files; cases: all \
                 present passes; one missing fails naming key and path; `cpDpuSiteYaml` absent \
                 with a DPU fails; named with `no DPU` warns; only `expectedMachines` absent \
                 warns.",
        run: Some(collaterals_present),
    },
    Check {
        id: "config.segments.admin",
        expected: "the admin segment fits the fleet: usable addresses beyond the reserved block cover counts.hosts with headroom, and its MTU is within pathMtu",
        detail: "Reads: `network.segments.admin`, `network.pathMtu`, `counts.hosts`, the \
                 `managed-host-boot-paths` decision; `reserve_first` from the admin \
                 table in the NICo TOML inside `collaterals.coreValues` (the site TOML merged \
                 over `configFiles.nicoApiConfig` when the values carry one, as nico-api merges \
                 them) whose `prefix` or \
                 `prefix_v6` is the planned admin prefix, or the only admin table when none \
                 names it (5, the default, only when the file is absent or has no admin \
                 table; an admin table without `reserve_first`, a file that does not parse, \
                 several admin tables none with the planned prefix, or a `reserve_first` that \
                 is not a non-negative integer, is a tool error for this row).\n\
                 Pass: usable addresses, counted as Core's allocator does (the prefix less the \
                 first `reserve_first` addresses from the network address, assumed 5 when the \
                 TOML is absent, less the broadcast \
                 address, less the gateway when it lies outside the reserved block), at or above \
                 `counts.hosts` with 20% spare, and the segment MTU within `pathMtu`; observed \
                 `10.10.60.0/24: 250 usable for 128 hosts, mtu 9000 within pathMtu 9000`.\n\
                 Warn: under 20% spare; observed `leaves 9 spare addresses for 240 hosts`; fix: \
                 widen the prefix before the fleet grows. A mixed fleet (HostInband-booting kinds among \
                 the others) that does not fit: `counts.hosts` is only an upper bound on the \
                 admin demand, so the shortfall is a warning naming both numbers; fix: confirm \
                 the DPU hosts fit or widen the prefix.\n\
                 Fail: fewer usable addresses than hosts (none at all fails a mixed fleet too), or MTU above `pathMtu`; observed names \
                 both numbers; fix: widen the prefix or lower `counts.hosts`, keep the MTU within \
                 `pathMtu`.\n\
                 Skip: the address demand (not the MTU) when every kind in the fleet boots on \
                 HostInband (Zero-DPU hosts, DPU hosts NICo flips to NIC mode, DPU hosts booting \
                 from an onboard NIC) and takes no admin address. Alignment and the gateway \
                 are the gate's rows and are not repeated.\n\
                 Test: the example spliced one line at a time; cases: 128 hosts passes; 300 \
                 fails; 240 warns; `pathMtu: 1500` fails naming both MTUs; a zero-DPU fleet, a \
                 NIC-mode fleet and an onboard-NIC fleet on a /29 admin segment pass; a mixed fleet on a /29 warns; \
                 `reserve_first = 130` in the TOML fails with 125 usable.",
        run: Some(admin_segment),
    },
    Check {
        id: "config.consistency.prefixes",
        expected: "prefixes across all collaterals aligned and disjoint, gateways inside",
        detail: "Reads: every prefix in the collaterals: the CP-DPU site yaml (control plane, \
                 service VIP, DPU loopback, VPC VRF loopback), the TOML's `[networks.*]` and \
                 `[pools.*]` prefixes (`prefix_v6` too) with their gateways, the MetalLB pool CIDRs when `metallbConfig` \
                 is named; the Kubernetes \
                 pod and service CIDRs from the site definition, which no collateral repeats.\n\
                 Pass: every prefix aligned to its mask, every pair of distinct prefixes \
                 disjoint (the managed loopback pool in unreserved controller loopback space \
                 excepted), every gateway of its prefix's family inside it (an IPv6-only Core \
                 table may keep a legacy IPv4 `gateway`, which Core does not apply); observed `N prefixes from 4 files, \
                 disjoint`.\n\
                 Fail: a misaligned prefix, an overlap, or a gateway outside; observed names both \
                 prefixes and the files that hold them (`[networks.rack1] 10.10.60.0/23 \
                 (nico-core.yaml) overlaps [networks.admin] 10.10.60.0/24 (nico-core.yaml)`); \
                 fix: correct the file named.\n\
                 Skip: never. The gate proves the same for site-def alone; this check proves it \
                 for the files. The same prefix twice in one file is an overlap; across files it \
                 is one prefix only for the VPC loopback pool the CP-DPU yaml mirrors from the \
                 TOML (`config.sitedef.agreement` compares them) and an overlap for any other \
                 pair, the Kubernetes CIDRs included, except `[pools.lo-ip]` inside \
                 `forgeDpuLoopbackPrefix`, a prefix or ranges alike, while it keeps clear of \
                 the control-plane DPUs' own loopbacks (the pools row and the gate hold it to \
                 those). MetalLB pools are carved \
                 from the service VIP prefix of their family (`forgeServiceVipPrefix`, the \
                 optional IPv6 `forgeServiceVipPrefixV6`): each CIDR or `first-last` range must \
                 lie inside it, an IPv6 entry with no IPv6 prefix stated fails, and none joins \
                 the disjointness matrix. The planned `forgeOverlayPrefixes` join it; the TOML's \
                 `deny_prefixes` and `site_fabric_prefixes` are aggregates mirroring planned \
                 prefixes and are not listed.\n\
                 Test: the example's collaterals copied and spliced; cases: the consistent set \
                 passes; a TOML segment shifted into another's range fails naming both; a \
                 gateway moved outside its prefix fails; a misaligned prefix in the site yaml \
                 fails; a Core network equal to the pod CIDR fails as an overlap.",
        run: Some(prefixes),
    },
    Check {
        id: "config.consistency.pools",
        expected: "pools sized to counts; the per-DPU ASN range clear",
        detail: "Reads: `forgeControlPlanePrefix`, `forgeServiceVipPrefix` (and \
                 `forgeServiceVipPrefixV6` when stated, sized for the DHCPv6 relay VIP), \
                 `forgeDpuLoopbackPrefix`, the BMC and hostInband segments, `kubernetes.apiVip`, \
                 `counts`, the ASN layout (`bgpAsnStart`, `bgpAsnEnd`, `asnLayout`, \
                 `datacenterAsn`), the decisions `optional-components`, \
                 `recursive-resolver-for-managed-machines` and `dpu-in-the-site-controllers` for \
                 the VIP count, and `nico-ntp.replicas` and `nico-dns.replicas` in \
                 `collaterals.coreValues` when it loads (3 and 2 otherwise). Where the collaterals repeat the pool values, \
                 `config.sitedef.agreement` compares them.\n\
                 Pass: the control-plane prefix holds a /31 per site controller and the DPU \
                 loopback prefix more addresses than site controllers, as the ISO builder \
                 requires; the service VIP prefix holds the VIPs the ticked components need (api, \
                 dhcp, pxe, sshConsole; one per `nico-dns` replica; REST and Keycloak with the \
                 REST group; one for observability; one per `nico-ntp` replica; the built-in unbound unless the \
                 resolver is external DNS; the Kubernetes API VIP when it lies inside; the DPF cluster \
                 VIP when `NICO_DPF_METALLB_POOL` has setup.sh render its Service and it lies inside); the per-DPU ASN \
                 pool (the range less the routes ASN and the site-controller ASNs) holds \
                 `counts.dpus`; the BMC segments together hold `counts.hosts`, and so do the \
                 hostInband segments when any is stated, each less the `reserve_first` of its \
                 `hostinband` table in the TOML (one with no table for its prefix is not counted \
                 while the fleet needs the segment, since Core allocates from its tables; a spare one \
                 counts less the network address alone), as the \
                 admin segment is counted; `[pools.lo-ip]` hands out none of the control-plane \
                 DPU loopbacks (`forgeDpuLoopbackPrefix` network + 1 to the controller count, as \
                 the ISO builder assigns them), whether or not the site definition states \
                 `network.pools.dpuLoopback`, and `[pools.vpc-dpu-lo]` none of the control-plane DPUs' \
                 VPC loopbacks (the first addresses of `network.fnn.vpcVrfLoopbackPrefix`, one per \
                 site controller) once `fnn.use_vpc_vrf_loopback` is on; the per-DPU pool does not contain \
                 `datacenterAsn`; observed one clause per pool with capacity and demand.\n\
                 Warn: a hostInband shortfall in a mixed fleet, short of no address at all, which fails (`counts.hosts` is only an upper bound \
                 on the hosts that boot there; a fleet with no such kind puts no demand on the \
                 segment), or a pool with under 20% spare.\n\
                 Fail: a pool too small, the datacenter ASN inside the per-DPU pool, a \
                 `ranges` entry of `[pools.lo-ip]` or `[pools.vpc-dpu-lo]` with an endpoint \
                 missing or no IPv4 address or a start above its end (named by index), \
                 `[pools.lo-ip]` absent or without prefix or ranges while `counts.dpus` is above \
                 zero, or `[pools.lo-ip]` handing out a control-plane DPU loopback; observed \
                 the pool, its capacity and the demand (`DPU ASNs: 6 for 128 dpus`), or the \
                 addresses handed out; fix names the field to widen, or the pool to move.\n\
                 Skip: the DPU loopback row when `dpu-in-the-site-controllers` is `no DPU`; the \
                 hostInband row when no hostInband segment is stated; never the check. The DPU \
                 rows pass with `0 dpus` observed when `counts.dpus` is 0. The tenant \
                 routing-profile ASN lives in the TOML and is `config.toml.rules`' row.\n\
                 Test: the example spliced; cases: the example passes; `counts.dpus: 200` fails \
                 the ASN row; `datacenterAsn` set inside the per-DPU range fails; a hostInband \
                 prefix narrowed to /26 for 128 hosts fails, and its TOML table's `reserve_first` \
                 counts against it; `counts.dpus: 0` passes; the \
                 control-plane prefix narrowed to /30 fails its row; a `[pools.lo-ip]` range \
                 over the control-plane loopbacks fails naming them with `dpuLoopback` omitted; \
                 the TOML without `[pools.lo-ip]` fails for 128 dpus and passes the row for 0.",
        run: Some(pools),
    },
    Check {
        id: "config.consistency.site-controllers",
        expected: "at least three site controllers and Postgres sized to the host count",
        detail: "Reads: an omitted `postgresql.volumeSize` or memory limit is the chart's default \
                 (10Gi, 16Gi) and an omitted `max_database_connections` is nico-api's (1000), \
                 each sized like a stated value; a stated size that is neither a quantity string \
                 nor a byte count, or a connection limit that is not a non-negative integer, \
                 fails; `hosts.siteControllers`, `counts.hosts`; `postgresql.enabled`, \
                 `instances`, `volumeSize` and `resources.limits.memory` in \
                 `collaterals.helmPrereqsValues`; `max_database_connections` in the TOML inside \
                 `collaterals.coreValues`; the sizing table in `register/sizing.yaml` (compiled \
                 in; `--sizing-table <file>` replaces it for a run): today the chart's own \
                 Postgres memory guidance, 4Gi to 500 hosts, 8Gi to 1,500, 16Gi to 5,000, from \
                 a measured 4,500-host ingestion; a column the table leaves out (volume, \
                 connections) is read for its shape and not judged; the `core-postgres` \
                 decision.\n\
                 Pass: three or more site controllers; three Postgres instances; volume, memory \
                 and connections at or above the table row for `counts.hosts`, connections \
                 within the 1024 the chart's Postgres accepts; observed `3 controllers; postgres \
                 3 instances, 50Gi, 8Gi, 500 connections for 128 hosts; sizing table from \
                 <source>`.\n\
                 Warn: a Postgres value below the table's row, or a host count beyond its last \
                 row; two Postgres instances, or one with `synchronousMode: false` (development).\n\
                 Fail: fewer than three controllers; zero Postgres instances; one with `synchronousMode` \
                 not `false` (the chart's default `true` demands a synchronous replica, so every \
                 write blocks); a Postgres value that is not a quantity or \
                 a count (`instances` included), or connections above 1024; observed names the value and the minimum; \
                 fix: add a controller; set `postgresql.instances` to 3, or `synchronousMode: \
                 false` for a development site; or correct the Postgres value named; beyond the \
                 table's last row, give `--sizing-table` a table that covers the fleet.\n\
                 Skip: the Postgres rows when `core-postgres` is `External Postgres`, pinned, \
                 implied, or read from `postgresql.enabled: false` when nothing pins it (observed \
                 says so); the controller count never.\n\
                 Test: the example's collaterals copied and spliced; cases: the example passes, \
                 naming the table in the observed text; two controllers fails; one instance with \
                 the default synchronous mode fails and with it off warns; a memory limit below \
                 the row warns naming both sizes; a volume size is read for its shape and not \
                 judged, the table having no volume column; a host count beyond the table's \
                 last row warns; external Postgres skips the Postgres rows only.",
        run: Some(site_controllers),
    },
    Check {
        id: "config.sitedef.agreement",
        expected: "every quantity present in both equal, key for key",
        detail: "Reads: the admin table is the `[networks.*]` entry with `type = \"admin\"` whose prefix \
                 is the planned one, or the only such entry, whatever its name; every quantity that appears both in site-def and in a collateral: in the \
                 CP-DPU site yaml `datacenterAsn`, `bgpAsnStart` against the MetalLB ASN \
                 (`asnLayout.siteControllerRoutes`, else `bgpAsnStart`), each node's ASN \
                 (`asnLayout.siteControllers`, else `bgpAsnStart` + nodeId) against \
                 `bgpAsnStart` + the node's sorted position, which the builder renders and \
                 takes no override for, MTU, name server, \
                 prefixes, the `fnn` VNI, loopback prefix and the three common route targets, \
                 every `routeTargetsToImport` key as a target `fnn.routeTargets` names, the set \
                 of nodeIds, and each node's hostName and MAC by nodeId; the yaml's \
                 `siteControllerRoutesAsn` against the ASN every TOML routing profile imports \
                 the site-controller target with; in the TOML `sitename`, `datacenter_asn`, `[networks.admin]`, each \
                 underlay segment by name, the pools (`vlan-id`, `vni`, `vpc-vni`, \
                 `external-vpc-vni`, `fnn-asn`, `vpc-dpu-lo`, `lo-ip` against `pools.dpuLoopback`, every range of each, so a split \
                 pool is not read as one), `[fnn.admin_vpc] vpc_vni`, `ntp_servers`, \
                 `dhcp_servers`, and beside the TOML `nico-api.hostname` and the \
                 `nico-pxe.bootArtifactContainers` image tags against `versions.bootArtifacts`, the \
                 service VIPs by key and the nico-dns and nico-ntp per-pod VIPs by position (an \
                 empty entry is an absence at its index, not a shorter list, a list pinning \
                 nothing is an absence at every index, and a dual-stack entry is compared with \
                 both its addresses); in the \
                 helm-prereqs values `siteName`; through the collateral loaders.\n\
                 Pass: every pair equal; observed `N keys compared across 3 files, all equal`.\n\
                 Fail: any pair differs; observed one clause per mismatch with the key, both \
                 values and the file (`site.name site1 vs nico-core.yaml sitename site2`); fix: \
                 pick one as the source and copy it.\n\
                 Skip: never. A key absent from a file is not reported here; that is the file's \
                 `.rules` check.\n\
                 Test: the example's collaterals copied and spliced; cases: the agreeing set \
                 passes; `sitename` changed in the TOML fails naming key, both values and file; \
                 `datacenterAsn` changed in site-def fails against both files; a key removed from \
                 the TOML is not a mismatch.",
        run: Some(agreement),
    },
    Check {
        id: "config.cp-dpu-yaml.rules",
        expected: "the CP-DPU site yaml rows of the register",
        detail: "Reads: `collaterals.cpDpuSiteYaml`, parsed with the builder's known keys; the \
                 `smn` decision where pinned or implied; `dpu-in-the-site-controllers`.\n\
                 Pass: only known keys; the required fields present (`bgpAsnStart`, the three \
                 prefixes, `siteControllerMtuSize`, `nameServer`, a non-empty `ubuntuPasswordHash`, \
                 `siteControllerNodes` with a non-empty, unique `hostName`, `mac`, `nodeId` 1..N); every ASN stated \
                 1 to 4294967295; the loopback \
                 prefix larger than N and the control-plane prefix at least 2N; with `fnn`: \
                 `siteControllerRoutesAsn`, `datacenterAsn`, `controlPlaneVni` and the three \
                 common route targets present, `vpcVrfLoopbackPrefix` at least N, \
                 `routeTargetsToImport` a map keyed `<asn>:<n>` in canonical decimal with none \
                 equal to a fixed import; `installWithLeafPassword` true or false; `fnn` present \
                 exactly when `smn` is `SMN on the control-plane DPU`; observed `site.yaml: N \
                 nodes, builder rules hold`.\n\
                 Warn: a placeholder MAC (`aa:aa:aa:aa:aa:aa` or all zero); observed names the \
                 node.\n\
                 Fail: an unknown key, a required field missing, a builder rule violated; \
                 observed quotes the rule as the builder would print it; fix: edit the field \
                 named.\n\
                 Skip: when `dpu-in-the-site-controllers` is `no DPU`.\n\
                 Test: `examples/control-plane-dpu/site.yaml` copied and spliced; cases: the \
                 fixture passes; a zero `siteControllerRoutesAsn` fails with the builder's ASN \
                 rule; `fnn` removed with SMN pinned on the DPU fails; \
                 `routeTargetsToImport` as a sequence fails with the builder's message; a \
                 placeholder MAC warns; `no DPU` skips.",
        run: Some(cp_dpu_rules),
    },
    Check {
        id: "config.toml.rules",
        expected: "the NICo TOML inside the Core values parses and meets its rows",
        detail: "Reads: the TOML string under `nicoApiSiteConfig` in `collaterals.coreValues`, \
                 parsed as TOML (a narrow mirror of the tables below, not Core's own config \
                 types, which would pull the whole Core build into this binary); the decisions \
                 `managed-host-boot-paths`, `credential-store`, `evpn-overlay-peering`, \
                 `measured-boot-attestation`, `optional-components`; the site-def network \
                 values.\n\
                 Pass: the TOML parses; `sitename` present; an `admin` segment when a host kind \
                 boots through the DPU and a `hostinband` segment when one boots on HostInband, \
                 each `[networks.*]` MTU within `pathMtu`; the site-wide DPU policy \
                 (`[site_explorer] dpu_policy`; at v2.0.10 `dpu_mode` with `dpu_mode`, \
                 `nic_mode`, `no_dpu`, as the release's key catalogue names it), the \
                 site-wide default a per-host `nic` or `ignore` in the expected machines \
                 overrides, fits the host kinds: `manage` (or absent) wherever a kind boots \
                 through the DPU, hosts booting from an onboard NIC included; `nic` for a fleet \
                 whose DPUs all serve as NICs; `ignore` for a zero-DPU fleet; every route target's `asn` is `datacenter_asn`, except that \
                 the site-controller target may be imported with the CP-DPU yaml's \
                 `siteControllerRoutesAsn` where that differs (`config.sitedef.agreement` \
                 compares the two files on it); the \
                 admin VPC exports `routeTargets.adminNetwork`; `deny_prefixes` covers the \
                 control-plane OOB and every BMC segment; `[secrets]` selects the credential \
                 store decided; `attestation_enabled` and `enable_route_servers` agree with their \
                 decisions; observed `nico-core.yaml: TOML parses, N tables, rules hold`.\n\
                 Warn: the deprecated `anycast_site_prefixes` key present; `[ib_config]`, \
                 `[nvlink_config]` or `[tracing]` absent while UFM, NVLink partitioning or \
                 Tracing is ticked; `dpu_policy` absent for a zero-DPU fleet; a fleet with kinds \
                 the site-wide policy does not fit (the NIC-mode or zero-DPU hosts of a mixed \
                 fleet, or a NIC-only fleet left at `manage`), whose per-host `nic` or `ignore` in \
                 the expected machines is not verified here; a `listen_mode` spelling Core does \
                 not read (it then listens with TLS).\n\
                 Fail: `siteConfig.enabled: false`, which leaves the TOML undeployed; a parse error (quoted with its line), a missing segment for a host kind, a \
                 segment MTU above `pathMtu`, a policy key or spelling the release does not \
                 read (both keys set included), a site-wide \
                 `dpu_policy` other than `manage` where a kind boots through the DPU, or other \
                 than `ignore` for a zero-DPU fleet, a route \
                 target with another ASN, a BMC prefix outside `deny_prefixes`, a store, \
                 attestation or peering setting contradicting its decision, `attestation_enabled` \
                 with `tpm_required = false` (attestation reads the TPM); observed names the \
                 table and key; fix names the key to edit.\n\
                 Skip: never.\n\
                 Test: the example's Core values copied and spliced; cases: the fixture passes; a \
                 misspelled table fails with the parser's line; `dpu_policy` flipped to `nic` \
                 fails naming the hosts booting through the DPU; at v2.0.10 `dpu_policy` fails \
                 as a key that release does not read, `dpu_mode = \"nic_mode\"` fails for the \
                 hosts booting through the DPU and `dpu_mode = \"dpu_mode\"` passes; both keys \
                 set fail; a mixed fleet at `manage` warns \
                 for the per-host overrides; a NIC-only fleet passes `nic` and warns at `manage`; \
                 a NIC-mode plus zero-DPU fleet at `nic` warns for the zero-DPU hosts; an unknown \
                 value fails; \
                 a segment MTU above `pathMtu` fails; the anycast key added warns; \
                 a BMC prefix dropped from `deny_prefixes` fails; the site-controller target \
                 imported with a split routes ASN passes while another target with it fails.",
        run: Some(toml_rules),
    },
    Check {
        id: "config.toml.keys",
        expected: "every top-level TOML key one the release knows, of its type, none deprecated",
        detail: "Reads: the TOML inside `collaterals.coreValues`; `versions.infraController`; the \
                 release's catalogue `register/toml-keys/<release>.yaml`, the top-level fields of \
                 Core's config struct at that tag with each one's TOML type and deprecation \
                 (compiled in; one file per release).\n\
                 Pass: every top-level key in the catalogue with a value of its type; observed \
                 `N of 104 keys set for v2.0.10`.\n\
                 Warn: a deprecated key present; observed names it and what replaces it.\n\
                 Fail: a key the release does not know (a typo, or a key of another release), or \
                 a value of another type; observed names the key and both types; fix: fix or drop \
                 the key, or correct `versions.infraController`.\n\
                 Skip: no catalogue for the release; observed names the releases that have one.\n\
                 Test: the example's TOML with `versions.infraController` set to v2.0.10; cases: \
                 the example passes; a misspelled key fails naming it; a deprecated key warns \
                 naming its replacement; a string where the schema takes an array fails naming \
                 both; a release without a catalogue skips.",
        run: Some(toml_keys),
    },
    Check {
        id: "config.helm-prereqs.rules",
        expected: "the helm-prereqs values rows",
        detail: "Reads: `collaterals.helmPrereqsValues`, `restValues`, `siteAgentValues`, the \
                 service keys of `coreValues` (nico-dhcp, nico-dns, nico-ntp, nico-pxe, unbound) \
                 and the MetalLB BGPPeers when `metallbConfig` is named; the decisions \
                 `recursive-resolver-for-managed-machines`, `credential-store`, \
                 `managed-host-dpu-generation`, `rest-api-auth`, `core-postgres`, `root-ca`, \
                 `optional-components`.\n\
                 Pass: every BGPPeer hostname selector names a site controller; nico-dns and \
                 nico-ntp carry one per-pod VIP per replica by position (entry i pins replica i, \
                 so an empty entry leaves that replica unpinned), under the \
                 `metallb.universe.tf/loadBalancerIPs` spelling MetalLB 0.14.5 reads; nico-pxe, and unbound with the \
                 built-in resolver, carry a VIP in that spelling (one in `metallb.io/` alone \
                 pins nothing); with the DHCPv6 relay switched on (`dhcp.v6Enabled` and \
                 `v6ExternalService.enabled`), `serviceVips.dhcpV6` planned and the relay \
                 Service pinned; nico-api's, nico-dhcp's and nico-ssh-console-rs's Services rendered and pinned, since \
                 `serviceVips.api`, `.dhcp` and `.sshConsole` are planned for every site; the nico-dns and nico-ntp Services \
                 rendered (`externalService.enabled: true`, and `nico-ntp.enabled` not false) before \
                 their per-pod pins count; `unbound.enabled: true` with the built-in resolver, the \
                 umbrella chart's default being off; `serviceVips.unbound` planned exactly when the \
                 resolver is the built-in unbound; every `externalService.type` stated is `LoadBalancer` (an empty one is the chart's default, so also \
                 passes), the \
                 only type MetalLB serves; Kea's `nameservers`, \
                 `provisioningServer` and `ntpServer` (from `config.kea.hookParameters`, or from \
                 the parameters of the libdhcp.so `hooks-libraries` entry of `config.keaConfigJsonRaw` when that is set, \
                 read as the JSON Kea expects, comments included (YAML that is not JSON fails; an \
                 `<?include?>` leaves the parameters unverified), since the chart \
                 then renders the raw value verbatim and ignores the structured block; with \
                 `nico-dhcp.config.enabled: false` the chart mounts an external ConfigMap this \
                 tool does not read, and the parameters are not verified) \
                 equal the unbound, nico-pxe and nico-ntp \
                 VIPs; with the built-in unbound, `forwarders.conf` lists \
                 `unboundForwardAddresses` and every `localData` name (the chart's list and raw \
                 `local-data:` A and AAAA records, with or without TTL and class, names compared without regard to case, in a `localConfig` conf the chart renders, both counted \
                 since unbound answers with every record; one it does \
                 not render fails, its records reaching no resolver) resolves to the right \
                 VIP; with external DNS (the decision, or `unbound.externalService.enabled` omitted or false, the chart's default, when \
                 none is pinned), Kea's `nameservers` is `network.nameServer` and the \
                 unbound service is off; `vault.kvSeeds` has the DPU factory root entry and the \
                 `bf4` entry when a BF4 generation is chosen; `rest.enabled` follows the ticked \
                 components, with `externalSecrets.enabled` not false where REST is installed \
                 with the in-cluster Postgres (the chart syncs the REST database credentials \
                 through External Secrets only, and setup.sh waits for them), and `rms.enabled` is true where an in-cluster RMS is installed; the REST values' Keycloak block follows \
                 `rest-api-auth`; the site-agent's Core address (`CORE_GRPC_ADDRESS`, else its fallback \
                 `CARBIDE_ADDRESS`; `NICO_ADDRESS` alone fails, no release reads it) names nico-api; \
                 `certManager.siteRoot.create` follows `root-ca`; \
                 observed `N rules hold across 5 files`.\n\
                 Warn: a value left at the chart's placeholder where the site differs (an empty \
                 `forward-addr`, a `localData` entry without addresses); an external Kea \
                 ConfigMap (`nico-dhcp.config.enabled: false`), whose parameters are not \
                 verified; REST with an external Postgres (`postgresql.enabled: false`), whose \
                 database credentials the operator creates, not verified here; `rms.enabled: true` with \
                 no in-cluster RMS, which provisions the RMS database and credentials and is \
                 right only to retain an existing release beside `--skip-rms`.\n\
                 Fail: a rule violated; observed names the file, the key, the value and the \
                 expectation; fix names the key.\n\
                 Skip: the REST rows when `optional-components` lacks `REST group`; the Vault \
                 rows when `credential-store` is `Postgres envelope-encrypted` (pinned, implied, or \
                 read from `[secrets] writer` when nothing pins it).\n\
                 Test: the example's collaterals copied and spliced; cases: the fixture passes; \
                 Kea's `provisioningServer` moved off the PXE VIP fails naming both; a \
                 `localData` entry emptied warns; `BF4 generic` pinned without its seed entry \
                 fails; REST unticked skips the REST rows; an empty per-pod entry fails naming \
                 its replica; `rms.enabled: true` beside `--skip-rms` warns.",
        run: Some(helm_prereqs_rules),
    },
    Check {
        id: "config.metallb.rules",
        expected: "MetalLB pools hold every service VIP; peers match the site controllers",
        detail: "Reads: `collaterals.metallbConfig`, a file or a kustomize directory whose \
                 `resources` are plain files (IPAddressPools, advertisements and BGPPeers, each name once within its kind); \
                 every `metallb.universe.tf/loadBalancerIPs` annotation in \
                 `collaterals.coreValues` (the spelling MetalLB 0.14.5, which setup.sh installs, \
                 reads; one in the `metallb.io/` spelling alone pins nothing, and it, two \
                 addresses of one family in one request, or a value that is not an address \
                 is this row's finding) and `network.serviceVips`, with `NICO_DPF_DPU_CLUSTER_VIP` \
                 when `NICO_DPF_METALLB_POOL` has setup.sh render its Service (whose `metallb.io/address-pool` \
                 spelling MetalLB 0.14.5 does not read, so the pool named has only to exist), as the VIPs; \
                 `hosts.siteControllers` with `torPeers` when present, the ASN layout, \
                 `forgeControlPlanePrefix`; the `dpu-in-the-site-controllers` decision.\n\
                 Pass: every VIP inside a pool (one whose `serviceAllocation` restricts namespaces is \
                 not evaluated for the VIPs only it holds, which warns, as does coverage only an \
                 advertisement with selectors could confirm), every pool entry disjoint from every other within \
                 and across pools (adjacent entries are fine), and over BGP every pool that holds a VIP covered \
                 by a BGPAdvertisement by name (coverage by an advertisement that selects pools by label, restricts \
                 announcing nodes or interfaces or names its peers is \
                 not evaluated and is said so in observed); one BGPPeer per site controller with `myASN` the \
                 routes ASN, `peerASN` the controller's DPU ASN and `peerAddress` the DPU's end \
                 of its control-plane /31 (`forgeControlPlanePrefix` address 2(nodeId-1)), as \
                 the ISO builder lays them out; with `no DPU`, one peer per `torPeers` entry of \
                 each controller instead; a peer is found by its hostname selector, else by \
                 `peerAddress`; observed `10 VIPs in 2 pools; 3 peers match`.\n\
                 Warn: an L2Advertisement and no BGPPeer (development and test only) with every \
                 VIP inside a pool covered by an L2Advertisement by name; observed `L2 mode`; \
                 with `no DPU` and no controller stating `torPeers`, the peers are not compared \
                 (observed says so) while the pools and VIPs still are.\n\
                 Fail: both BGPPeers and an L2Advertisement in the manifest (one mode); a VIP \
                 outside every pool, or ending in .0 or .255 in a pool that sets \
                 `avoidBuggyIPs` (MetalLB 0.14.5 withholds those), or whose Service requests \
                 another pool (`metallb.universe.tf/address-pool`) or one the configuration does \
                 not define, a `loadBalancerIPs` annotation MetalLB refuses (not an address, an \
                 empty entry, two of one family) or does not read (`metallb.io/` alone), a dual-stack pin whose \
                 addresses no one pool hands out (a Service's addresses come from one pool), two pool entries sharing an address (MetalLB \
                 refuses the configuration), a pool holding a VIP that no advertisement \
                 covers (in L2 mode too) or that nothing announces (no BGPPeer and no \
                 L2Advertisement); a peer missing, one the layout does not expect, one selecting a controller the layout gives another session, or with a wrong \
                 ASN or address; a peer whose node selector is not `kubernetes.io/hostname In` \
                 (the check does not evaluate other selectors); observed names the VIP or the \
                 peer and both values; fix: edit the pool or the peer.\n\
                 Skip: no `collaterals.metallbConfig`: another tool renders MetalLB; observed \
                 says so.\n\
                 Test: the example's collaterals copied and spliced; cases: the fixture passes; \
                 the internal pool narrowed so a VIP falls outside fails naming it; an entry \
                 overlapping another fails naming both while adjacent entries pass; one peer's \
                 `peerASN` off fails naming both; with `no DPU` and `torPeers` the peers are \
                 compared with the ToRs and the DPU peers are reported missing; with `no DPU` \
                 and no `torPeers` the row warns that the peers are not compared.",
        run: Some(metallb_rules),
    },
    Check {
        id: "config.setup.command",
        expected: "--skip-* flags agree with the decisions",
        detail: "Reads: `setup.command` and the `setup.env` variables that select components \
                 (`NICO_SKIP_DPF`, `NICO_INSTALL_DPF`, `NICO_SKIP_RMS`, `NICO_INSTALL_RMS`, \
                 `WITH_OBSERVABILITY`, `NICO_INSTALL_CONTOUR`), resolved as `setup.sh` does (a \
                 switch wins over its variable); the decisions `optional-components`, `dpf`, \
                 `rms`, `observability` where pinned or implied; `collaterals.coreValues` and \
                 `metallbConfig` as paths.\n\
                 Pass: each component's effective state agrees with the decisions (RMS and the \
                 REST group ticked exactly when installed, DPF installed exactly when `dpf` is \
                 `Install`, observability and Contour on exactly when ticked, `--site-overlay` \
                 exactly when ticked); `--core-values` and `--metallb-config` name the \
                 collateral: by identity when the operand is absolute, or relative with setup.sh \
                 named by an absolute path (the script reads it from its own directory), else by \
                 trailing path components; omitted, the script's own `values/<file>` is the \
                 collateral by identity when the script path is absolute; observed the switches \
                 found and which decisions were not pinned.\n\
                 Warn: `--skip-dpf` while the TOML carries `[dpf.deployments.*]`, which setup.sh \
                 then leaves undeployed, each deployment named; an operand or default whose file is not present here, or \
                 a relative operand after a `cd`, so the collateral is not verified as the file \
                 setup.sh reads, as is one whose place relative to the script's directory \
                 (`helm-prereqs/` for a bare `./setup.sh`) is not the collateral's; the fix names the remedy of each warning.\n\
                 Fail: a flag contradicting a decision, or missing for an unticked component; \
                 `--skip-vault` (or `NICO_SKIP_VAULT`) with Core deployed while the credential \
                 store is Vault KV or `[secrets] backends` is omitted or lists vault, which \
                 setup.sh's Vault-free preflight refuses (a warning instead, like the `[dpf]` scan, \
                 when `--core-values` names a file not present here); a \
                 values flag naming another file; `--metallb-config` given with no `metallbConfig` \
                 collateral, or omitted with none (setup.sh applies its default file unchecked); \
                 observed names the flag and the decision; fix: \
                 edit the command or the decision.\n\
                 Skip: a `setup.command` that does not run `setup.sh` (another tool deploys the \
                 site); observed says so. A `bash -c` string from a value this tool cannot read warns instead: whether it \
                 runs setup.sh is not verified. A relative `--core-values` operand names the \
                 collateral when the collateral's path ends with `helm-prereqs/<operand>`; a copy \
                 elsewhere with the same tail is indistinguishable here, so run setup.sh by its \
                 absolute path to have the file verified by identity. A decision that is neither pinned nor implied is not compared; \
                 `config.derived.decisions` reads it from the command instead.\n\
                 Test: `setup.command` spliced in the example; cases: the example passes; \
                 `--skip-rms` removed with RMS unticked fails; `--skip-dpf` added with `dpf: \
                 Install` pinned fails; `--core-values other.yaml` fails naming both paths; a \
                 relative operand with an absolute script path is compared by identity and one \
                 not present here warns; `--metallb-config` omitted with no collateral fails; \
                 `NICO_SKIP_DPF: \"true\"` with `dpf: Install` pinned fails.",
        run: Some(setup_command),
    },
    Check {
        id: "config.setup.env",
        expected: "required NICO_* variables set for the ticked components; image tags equal versions",
        detail: "Reads: `setup.env` and the assignments around the invocation in `setup.command`; \
                 `versions`; the skip variables for \
                 what is installed; the \
                 decision `registry-authentication` where pinned; the `helm_repo_url` of every \
                 `[dpf.services.<service>]` in the TOML inside `collaterals.coreValues`.\n\
                 Pass: every variable `setup.sh` requires for what the command installs is \
                 present by name (`NICO_IMAGE_REGISTRY`, `NICO_CORE_IMAGE_TAG`, \
                 `NICO_REST_IMAGE_TAG`, `NICO_RMS_IMAGE_TAG`, `NICO_DPF_DPU_INTERFACE`, \
                 `NICO_DPF_DPU_CLUSTER_VIP`, the last two unless \
                 `NICO_DPF_EXISTING_CLUSTER_KUBECONFIG` is set, which leaves the DPU cluster VIP and \
                 its MetalLB pool unused; `REGISTRY_PULL_SECRET` with credentialed pulls); a \
                 `{ from: ... }` source counts as present; `NICO_DPF_DPU_CLUSTER_VIP` is an IP \
                 address none of `network.serviceVips` holds, its Service being one of its own; \
                 `NICO_CORE_IMAGE_TAG` equals \
                 `versions.infraController`, `NICO_REST_IMAGE_TAG` equals `versions.nicoRest`, \
                 `NICO_RMS_IMAGE_TAG` equals `versions.nvRms` and `NICO_DPF_IMAGE_TAG` equals \
                 `versions.docaPlatform` where both are stated and the command installs the \
                 component; every DPF service `helm_repo_url` \
                 equals one of `NICO_DPF_HELM_REPO_CARBIDE`, `_OCI`, `_HTTPS` (the variable, or \
                 `setup.sh`'s default when unset; one from a secret source is not compared, so a URL \
                 only it could name warns); observed `12 variables; tags equal versions; 1 \
                 DPF repository matches`.\n\
                 Warn: a `setup.env` variable setup.sh does not read (the list of the ones it \
                 reads is kept in src/setup_cmd.rs, checked against the script by a test); a \
                 required variable assigned a shell expression on the command line \
                 (`${SITE_IFACE:-}`), whose presence at run time is not verified here; \
                 observed names it.\n\
                 Fail: a required variable absent, a tag differing from `versions`, a DPF \
                 repository the variables do not name; observed names the variable and both \
                 values; fix: set it.\n\
                 Skip: the DPF rows when the command has `--skip-dpf`; the RMS row with \
                 `--skip-rms`; the REST row with `--skip-rest`; the whole row when the command does \
                 not run `setup.sh`.\n\
                 Test: `setup.env` spliced, with `examples/helm-prereqs/values/nico-core.yaml`; \
                 cases: the example passes; `NICO_CORE_IMAGE_TAG` changed fails naming both tags; \
                 `NICO_DPF_DPU_INTERFACE` removed fails; the same with `--skip-dpf` in the command \
                 passes; both DPU cluster variables replaced by \
                 `NICO_DPF_EXISTING_CLUSTER_KUBECONFIG` pass; the DPF repository changed in the \
                 TOML fails naming it.",
        run: Some(setup_env),
    },
    Check {
        id: "config.derived.decisions",
        expected: "derived decisions read from the files agree with any pinned or implied value",
        detail: "Reads: every register entry with `stated: false`, read from its source (the \
                 setup command, `setup.env`, the TOML tables, the Helm values, the CP-DPU site \
                 yaml) by the readers in `src/derived.rs`; the values pinned under `decisions` \
                 or implied by the register's rules.\n\
                 Pass: every derived entry resolves and every pinned or implied value equals \
                 what the files say; observed `44 derived, 6 pinned or implied, all agree`.\n\
                 Warn: an entry the files leave ambiguous between options and nothing pins it \
                 (`smn` without a site yaml, `dpf` and \
                 the other command-read entries when `setup.command` does not run `setup.sh`); \
                 observed names the entry and the candidates; fix: pin it under `decisions`.\n\
                 Fail: a pinned or implied value the files contradict (`dpf: pinned Skip, files \
                 say Install`), including a pin outside the candidates of an ambiguous entry \
                 (`BF3` pinned where the files allow only the BF4 variants) and a multi-select \
                 pin that lacks a member the files select (`optional-components` without `UFM` \
                 while `ib_config.enabled` is true). Where the files do not settle whether a \
                 component is installed (DPF under another deployer), a pin consistent with \
                 either alternative stands and one that fits neither fails naming both \
                 (`managed-host-dpu-generation: BF3` for a BF4 fleet against BF3 and BF4 \
                 deployments: `BF3 + BF4 generic if installed, else Not applicable`); fix: drop \
                 the pin or change the file.\n\
                 Skip: never.\n\
                 Test: `decisions` spliced with the example's collaterals; cases: the example \
                 passes; `dpf: Skip` pinned against the example command fails naming both; \
                 `credential-store` pinned to the value the TOML holds passes; the `[secrets]` \
                 table removed reads `credential-store` as Vault KV, Core's default, and passes.",
        run: Some(derived_decisions),
    },
];

/// Every path under `collaterals` resolves to a file, and the CP-DPU site yaml
/// is named exactly when the site controllers carry a DPU. Written first because
/// every other row of this checklist reads one of them, and as the worked example
/// of a check: look at `ctx`, return what you observed, the harness does the rest.
fn collaterals_present(ctx: &Ctx) -> eyre::Result<Outcome> {
    let c = &ctx.sd.collaterals;
    let no_dpu = ctx.decided("dpu-in-the-site-controllers", "no DPU");
    let named: Vec<(&str, &std::path::Path)> = [
        ("cpDpuSiteYaml", c.cp_dpu_site_yaml.as_deref()),
        ("helmPrereqsValues", Some(c.helm_prereqs_values.as_path())),
        ("coreValues", Some(c.core_values.as_path())),
        ("restValues", Some(c.rest_values.as_path())),
        ("siteAgentValues", Some(c.site_agent_values.as_path())),
        ("metallbConfig", c.metallb_config.as_deref()),
        ("expectedMachines", c.expected_machines.as_deref()),
    ]
    .into_iter()
    .filter_map(|(k, p)| p.map(|p| (k, p)))
    .collect();
    // Every problem in one row, so one run shows everything to fix.
    let mut missing: Vec<String> = Vec::new();
    if !no_dpu && c.cp_dpu_site_yaml.is_none() {
        missing.push(
            "cpDpuSiteYaml: not named, while dpu-in-the-site-controllers is a DPU".to_string(),
        );
    }
    // `expectedMachines` is read from step 7; a provider may name it before writing it.
    let mut later: Vec<String> = Vec::new();
    let present = |k: &str, p: &std::path::Path| {
        let path = ctx.resolve(p);
        path.is_file()
            || (k == "metallbConfig"
                && ["kustomization.yaml", "kustomization.yml", "Kustomization"]
                    .iter()
                    .any(|f| path.join(f).is_file()))
    };
    for (k, p) in named.iter().filter(|(k, p)| !present(k, p)) {
        if *k == "expectedMachines" {
            later.push(format!("{k}: {}", p.display()));
        } else {
            missing.push(format!("{k}: {}", p.display()));
        }
    }
    if !missing.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("missing {}", missing.join(", ")),
            fix: "fix the path in site-def.yaml or put the file there; name the \
                  scripts/control-plane-dpu site yaml when the controllers carry a DPU"
                .to_string(),
        });
    }
    // Both warnings in one row, like the failures above.
    let mut warnings: Vec<(&str, &str)> = Vec::new();
    if no_dpu && c.cp_dpu_site_yaml.is_some() {
        warnings.push((
            "cpDpuSiteYaml named although the site controllers carry no DPU",
            "drop it, or correct dpu-in-the-site-controllers",
        ));
    }
    let later = (!later.is_empty())
        .then(|| format!("not yet present, needed from step 7: {}", later.join(", ")));
    if let Some(later) = &later {
        warnings.push((
            later,
            "write the expected-machines file before the ingest checklist",
        ));
    }
    if !warnings.is_empty() {
        return Ok(Outcome::Warn {
            observed: warnings
                .iter()
                .map(|(o, _)| *o)
                .collect::<Vec<_>>()
                .join("; "),
            fix: warnings
                .iter()
                .map(|(_, f)| *f)
                .collect::<Vec<_>>()
                .join("; "),
        });
    }
    Ok(Outcome::Pass(format!("{} files present", named.len())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::register::Register;

    #[test]
    fn a_missing_collateral_names_the_key_and_path() {
        let sd = crate::sitedef::parse(include_str!("../../examples/site-def.yaml")).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: std::path::Path::new("/nonexistent/site-def.yaml"),
            decisions: &dec,
            evidence: None,
        };
        match collaterals_present(&ctx).unwrap() {
            Outcome::Fail { observed, .. } => {
                assert!(observed.contains("coreValues:"), "{observed}");
            }
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    /// `setup.sh --metallb-config` takes a file or a kustomize directory; so does the row.
    #[test]
    fn a_kustomize_directory_is_a_present_metallb_config() {
        let dir = tempfile::tempdir().unwrap();
        let sd = crate::sitedef::parse(include_str!("../../examples/site-def.yaml")).unwrap();
        let c = &sd.collaterals;
        for rel in [
            c.cp_dpu_site_yaml.as_deref().unwrap(),
            &c.helm_prereqs_values,
            &c.core_values,
            &c.rest_values,
            &c.site_agent_values,
            c.expected_machines.as_deref().unwrap(),
        ] {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
        }
        let kustomize = dir.path().join(c.metallb_config.as_deref().unwrap());
        std::fs::create_dir_all(&kustomize).unwrap();
        std::fs::write(kustomize.join("kustomization.yaml"), "resources: []\n").unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let site_def_path = dir.path().join("site-def.yaml");
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def_path,
            decisions: &dec,
            evidence: None,
        };
        assert!(
            matches!(collaterals_present(&ctx).unwrap(), Outcome::Pass(_)),
            "{:?}",
            collaterals_present(&ctx).unwrap()
        );
        std::fs::remove_file(kustomize.join("kustomization.yaml")).unwrap();
        match collaterals_present(&ctx).unwrap() {
            Outcome::Fail { observed, .. } => {
                assert!(observed.contains("metallbConfig:"), "{observed}")
            }
            other => panic!("a bare directory is not a kustomize directory: {other:?}"),
        }
    }

    /// The expected-machines file is a step-7 input; naming it early is not a failure.
    #[test]
    fn an_absent_expected_machines_file_only_warns() {
        let dir = tempfile::tempdir().unwrap();
        let sd = crate::sitedef::parse(include_str!("../../examples/site-def.yaml")).unwrap();
        let c = &sd.collaterals;
        for rel in [
            c.cp_dpu_site_yaml.as_deref().unwrap(),
            &c.helm_prereqs_values,
            &c.core_values,
            &c.rest_values,
            &c.site_agent_values,
            c.metallb_config.as_deref().unwrap(),
        ] {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
        }
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let site_def_path = dir.path().join("site-def.yaml");
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def_path,
            decisions: &dec,
            evidence: None,
        };
        match collaterals_present(&ctx).unwrap() {
            Outcome::Warn { observed, .. } => {
                assert!(observed.contains("expectedMachines:"), "{observed}");
            }
            other => panic!("expected a warning, got {other:?}"),
        }
        // With the controllers carrying no DPU as well, both warnings share the row.
        let mut sd = sd;
        sd.decisions.insert(
            "dpu-in-the-site-controllers".to_string(),
            crate::sitedef::DecisionValue::One("no DPU".to_string()),
        );
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def_path,
            decisions: &dec,
            evidence: None,
        };
        match collaterals_present(&ctx).unwrap() {
            Outcome::Warn { observed, fix } => {
                assert!(
                    observed.contains("cpDpuSiteYaml") && observed.contains("expectedMachines:"),
                    "{observed}"
                );
                assert!(
                    fix.contains("drop it") && fix.contains("expected-machines"),
                    "{fix}"
                );
            }
            other => panic!("expected one warning row, got {other:?}"),
        }
    }
}

/// Every address of a prefix, network and broadcast included; an IPv6 prefix wider
/// than 64 bits of hosts saturates, which is "more than any fleet".
fn addresses(p: &IpNet) -> u64 {
    match p {
        IpNet::V4(p) => 1u64 << (32 - u32::from(p.prefix_len())),
        IpNet::V6(p) => {
            let host_bits = 128 - u32::from(p.prefix_len());
            if host_bits >= 64 {
                u64::MAX
            } else {
                1u64 << host_bits
            }
        }
    }
}

/// Addresses hosts can take, counted as Core's allocator (`ip_allocator.rs`) reserves
/// them: the first `reserved` addresses from the network address, the broadcast address
/// (both only when the prefix is wide enough to have them), and the gateway when it lies
/// outside the reserved block; duplicates count once.
fn usable(p: &IpNet, reserved: u64, gateway: Option<IpAddr>) -> u64 {
    let size = addresses(p);
    let has_ends = match p {
        IpNet::V4(v4) => v4.prefix_len() < 31,
        IpNet::V6(v6) => v6.prefix_len() < 127,
    };
    let mut taken = reserved.min(size);
    if has_ends {
        taken = taken.max(1); // the network address is the first reserved one
        taken += 1; // broadcast
    }
    // Addresses from the start of the prefix that are already counted above.
    let head = if has_ends { reserved.max(1) } else { reserved };
    let gateway_index = gateway.and_then(|g| match (p, g) {
        (IpNet::V4(p), IpAddr::V4(g)) if p.contains(&g) => {
            Some(u64::from(u32::from(g) - u32::from(p.network())))
        }
        (IpNet::V6(p), IpAddr::V6(g)) if p.contains(&g) => {
            u64::try_from(u128::from(g) - u128::from(p.network())).ok()
        }
        _ => None,
    });
    if let Some(i) = gateway_index
        && i >= head
        && !(has_ends && i == size - 1)
    {
        taken += 1;
    }
    size.saturating_sub(taken)
}

#[cfg(test)]
mod usable_tests {
    use super::*;

    /// The counts Core's allocator leaves, on the boundaries a reviewer asked about.
    #[test]
    fn usable_counts_match_the_allocator() {
        let cases: &[(&str, u64, Option<&str>, u64)] = &[
            ("10.10.60.0/24", 5, Some("10.10.60.1"), 250), // gateway inside the block
            ("10.10.60.0/24", 5, Some("10.10.60.254"), 249), // gateway outside it
            ("10.10.60.0/24", 0, Some("10.10.60.0"), 254), // gateway on the network address
            ("fd00:1::/124", 5, Some("fd00:1::1"), 10),
            ("fd00:1::/124", 0, Some("fd00:1::"), 14),
            ("10.10.60.0/31", 0, Some("10.10.60.0"), 1), // point to point: no ends
        ];
        for (prefix, reserved, gateway, want) in cases {
            let p: IpNet = prefix.parse().unwrap();
            let g = gateway.map(|g| g.parse().unwrap());
            assert_eq!(
                usable(&p, *reserved, g),
                *want,
                "{prefix} reserve {reserved} gateway {gateway:?}"
            );
        }
    }
}

/// The admin table's `reserve_first` from the NICo TOML inside the Core values, or the
/// default when the file does not load: Core passes this count to its allocator as the
/// first addresses it never hands out.
fn admin_reserve_first(ctx: &Ctx) -> eyre::Result<u64> {
    Ok(network_reserve_first(
        ctx,
        "admin",
        ctx.sd.network.segments.admin.prefix,
        ADMIN_RESERVED,
        true,
    )?
    .map_or(ADMIN_RESERVED, |(reserved, _)| reserved))
}

/// `reserve_first` and the gateway of the Core network table of `net_type` for the segment
/// planned as `planned`; `Some(default)` when there is no TOML to read, `None` when the TOML
/// has no table for the segment. With `lone_fallback`, a single table of the type is the planned
/// one even when its prefix differs (the admin segment, of which Core needs one); without
/// it, only a prefix match selects the table.
fn network_reserve_first(
    ctx: &Ctx,
    net_type: &str,
    planned: IpNet,
    default: u64,
    lone_fallback: bool,
) -> eyre::Result<Option<(u64, Option<IpAddr>)>> {
    use eyre::Context as _;
    let path = ctx.resolve(&ctx.sd.collaterals.core_values);
    if !path.is_file() {
        // Absence is `config.collaterals.present`'s row: the admin segment assumes Core's
        // default; a segment Core needs a table for has none to allocate from.
        return Ok(lone_fallback.then_some((default, None)));
    }
    let text =
        std::fs::read_to_string(&path).wrap_err_with(|| format!("reading {}", path.display()))?;
    // Read as the other Core checks read the file, merge keys resolved.
    let values = collaterals::parse_yaml(&path, &text)?;
    // The umbrella chart nests the nico-api subchart's values under `nico-api`; a file
    // without that key carries no TOML this deployment reads.
    let Some(root) = values.get("nico-api") else {
        // The nico-api chart's own layout, whose TOML the umbrella never reads: refused as
        // the Core values loader refuses it, not read as a file with no TOML.
        if values.get("siteConfig").is_some() {
            eyre::bail!(
                "{}: siteConfig is at the top level, the nico-api chart's own layout; setup.sh installs the umbrella chart, which reads the subchart's values under `nico-api:`, so this TOML would not be deployed",
                path.display()
            );
        }
        // A readable file with no nico-api values has no table: the caller decides what
        // that means (the admin segment keeps its default; a hostInband segment is not
        // credited).
        return Ok(None);
    };
    // nico-api merges the site TOML over the global one, key by key: the global file is
    // `configFiles.nicoApiConfig` when the values carry one, else the chart's built-in
    // file, which has no network tables. No TOML in the file names no `reserve_first`, so
    // Core's default applies; whether the TOML has to be there is the config checklist's
    // question.
    // A present value that is not text is an error: the chart renders the key as text
    // (`nindent`), so such a file does not install.
    let toml_text = |section: &str, key: &str| -> eyre::Result<Option<&str>> {
        match root.get(section).and_then(|c| c.get(key)) {
            None | Some(serde_yaml::Value::Null) => Ok(None),
            Some(v) => match v.as_str() {
                Some(t) => Ok((!t.trim().is_empty()).then_some(t)),
                None => Err(eyre::eyre!(
                    "{}: nico-api.{section}.{key} is not a string",
                    path.display()
                )),
            },
        }
    };
    let global_text = toml_text("configFiles", "nicoApiConfig")?;
    // The chart renders the site TOML only while `siteConfig.enabled` is true (its
    // default): a disabled file's tables allocate nothing.
    // `null` too: Helm drops the key, which the chart's gate reads as unset.
    let site_enabled = match root.get("siteConfig").and_then(|c| c.get("enabled")) {
        None => true,
        Some(serde_yaml::Value::Null) => false,
        Some(v) => v.as_bool() != Some(false),
    };
    let site_text = if site_enabled {
        toml_text("siteConfig", "nicoApiSiteConfig")?
    } else {
        None
    };
    // A values file with no TOML gives Core no network table at all: nothing to allocate
    // from, which the caller weighs (the admin segment keeps its default).
    if global_text.is_none() && site_text.is_none() {
        return Ok(None);
    }
    let mut table = toml::Table::new();
    for (which, text) in [("global", global_text), ("site", site_text)] {
        if let Some(text) = text {
            let parsed = collaterals::parse_toml(
                &path,
                if which == "global" { "global " } else { "" },
                text,
            )?;
            collaterals::merge_toml(&mut table, parsed);
        }
    }
    // Core allows several networks of a type; the planned segment's table is the one whose
    // prefix matches.
    let admins: Vec<&toml::Table> = table
        .get("networks")
        .and_then(toml::Value::as_table)
        .map(|networks| {
            networks
                .values()
                .filter_map(toml::Value::as_table)
                .filter(|t| t.get("type").and_then(toml::Value::as_str) == Some(net_type))
                .collect()
        })
        .unwrap_or_default();
    let has_prefix = |t: &toml::Table| {
        ["prefix", "prefix_v6"].into_iter().any(|k| {
            t.get(k)
                .and_then(toml::Value::as_str)
                .and_then(|p| p.parse::<IpNet>().ok())
                .is_some_and(|p| p == planned)
        })
    };
    let admin = match admins.iter().find(|t| has_prefix(t)) {
        Some(t) => Some(*t),
        None if !lone_fallback => None,
        None if admins.len() <= 1 => admins.first().copied(),
        None => {
            eyre::bail!(
                "{}: {} {net_type} tables in the TOML and none has prefix {planned}",
                path.display(),
                admins.len()
            );
        }
    };
    // The TOML has no table for the segment: the caller decides what that means.
    let Some(admin) = admin else {
        return Ok(None);
    };
    // Core requires `reserve_first` in a network table (its `NetworkDefinition` has no
    // default), so an absent key is an error, as is a value Core would reject.
    let reserved = match admin.get("reserve_first") {
        None => {
            eyre::bail!(
                "{}: the {net_type} table for {planned} has no reserve_first, which nico-api requires",
                path.display()
            );
        }
        Some(v) => match v.as_integer() {
            Some(n) if n >= 0 => n as u64,
            _ => {
                eyre::bail!(
                    "{}: the {net_type} table for {planned} has reserve_first = {v}, not a non-negative integer",
                    path.display()
                );
            }
        },
    };
    // The gateway Core's allocator keeps back is the table's, where it states one.
    let gateway = admin
        .get("gateway")
        .and_then(toml::Value::as_str)
        .and_then(|g| g.parse::<IpAddr>().ok());
    Ok(Some((reserved, gateway)))
}

/// Addresses the TOML's `[networks.admin] reserve_first` keeps back by default,
/// gateway included, before any host gets one.
const ADMIN_RESERVED: u64 = 5;
/// Below this share of spare addresses the segment passes with a warning.
const HEADROOM_PERCENT: u64 = 20;

/// Unit-of-work sample: one row, one function, one test table. The admin
/// segment is where every managed host gets its address, so it has to hold
/// `counts.hosts` beyond the reserved block, with room to grow, and its MTU
/// cannot exceed the path MTU the fabric guarantees. Alignment and the gateway
/// being inside the prefix are the gate's rows and are not repeated here.
fn admin_segment(ctx: &Ctx) -> eyre::Result<Outcome> {
    let n = &ctx.sd.network;
    let seg = &n.segments.admin;
    // The kinds that boot on HostInband (`INBAND_KINDS`: zero-DPU, NIC-mode and onboard-NIC
    // hosts) take no admin address. The site definition counts hosts without their kind,
    // so for a mixed fleet `counts.hosts` is only an upper bound on the admin demand.
    let inband = |k: &String| INBAND_KINDS.contains(&k.as_str());
    let kinds = ctx.decision("managed-host-boot-paths");
    let inband_only = kinds.is_some_and(|kinds| !kinds.is_empty() && kinds.iter().all(inband));
    let mixed = !inband_only && kinds.is_some_and(|k| k.iter().any(inband));
    let hosts = if inband_only {
        0
    } else {
        u64::from(ctx.sd.counts.hosts)
    };
    let reserved = admin_reserve_first(ctx)?;
    let usable = usable(&seg.prefix, reserved, Some(seg.gateway));
    let mut problems = Vec::new();
    let mut warnings = Vec::new();

    if usable == 0 && hosts > 0 {
        // Whatever the mix of kinds, hosts that boot here need at least one address.
        problems.push(format!(
            "{} has no usable address beyond the reserved block for the hosts that boot on it",
            seg.prefix
        ));
    } else if usable < hosts && mixed {
        warnings.push(format!(
            "{} has {usable} usable addresses for at most {hosts} hosts; counts.hosts includes \
             hosts that boot on HostInband and take no admin address",
            seg.prefix
        ));
    } else if usable < hosts {
        problems.push(format!(
            "{} has {usable} usable addresses for {hosts} hosts",
            seg.prefix
        ));
    } else if hosts > 0
        && u128::from(usable - hosts) * 100 < u128::from(hosts) * u128::from(HEADROOM_PERCENT)
    {
        warnings.push(format!(
            "{} leaves {} spare addresses for {hosts} hosts, under {HEADROOM_PERCENT}% headroom",
            seg.prefix,
            usable - hosts
        ));
    }
    if seg.mtu > n.path_mtu {
        problems.push(format!("mtu {} exceeds pathMtu {}", seg.mtu, n.path_mtu));
    }

    if !problems.is_empty() {
        return Ok(Outcome::Fail {
            observed: problems.join("; "),
            fix:
                "widen the admin prefix or lower counts.hosts; keep the segment MTU within pathMtu"
                    .to_string(),
        });
    }
    if !warnings.is_empty() {
        return Ok(Outcome::Warn {
            observed: warnings.join("; "),
            fix: if mixed {
                "confirm the DPU hosts fit the admin prefix, or widen it".to_string()
            } else {
                "widen the admin prefix before the fleet grows".to_string()
            },
        });
    }
    Ok(Outcome::Pass(if inband_only {
        format!(
            "{}: the fleet boots on HostInband, no admin addresses needed; mtu {} within pathMtu {}",
            seg.prefix, seg.mtu, n.path_mtu
        )
    } else {
        format!(
            "{}: {usable} usable for {hosts} hosts (reserve_first {reserved}), mtu {} within pathMtu {}",
            seg.prefix, seg.mtu, n.path_mtu
        )
    }))
}

#[cfg(test)]
mod admin_segment_tests {
    use super::*;
    use crate::register::Register;

    const EXAMPLE: &str = include_str!("../../examples/site-def.yaml");

    /// The example with one line changed, run through the check.
    fn outcome(from: &str, to: &str) -> Outcome {
        assert!(
            EXAMPLE.contains(from),
            "splice target `{from}` not in the example"
        );
        let mut text = EXAMPLE.replacen(from, to, 1);
        if INBAND_KINDS.iter().any(|k| to.contains(k)) {
            // A /29 for 128 hosts: only the HostInband exemption can make it pass.
            text = text.replacen(
                "admin:           { prefix: 10.10.60.0/24, gateway: 10.10.60.1",
                "admin:           { prefix: 10.10.60.0/29, gateway: 10.10.60.1",
                1,
            );
        }
        let sd = crate::sitedef::parse(&text).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: std::path::Path::new("examples/site-def.yaml"),
            decisions: &dec,
            evidence: None,
        };
        admin_segment(&ctx).unwrap()
    }

    /// A Core values file that carries no TOML names no reservation: the default holds.
    #[test]
    fn a_values_file_without_the_toml_uses_the_default_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let values = dir.path().join("helm-prereqs/values");
        std::fs::create_dir_all(&values).unwrap();
        std::fs::write(values.join("nico-core.yaml"), "nico-api:\n  replicas: 1\n").unwrap();
        let site_def = dir.path().join("site-def.yaml");
        std::fs::write(&site_def, EXAMPLE).unwrap();
        let sd = crate::sitedef::load(&site_def).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def,
            decisions: &dec,
            evidence: None,
        };
        assert_eq!(admin_reserve_first(&ctx).unwrap(), ADMIN_RESERVED);
    }

    /// With two admin networks, the planned segment's table decides, not the first one
    /// (`aaa_other` sorts first, so a first-table lookup would read its 5).
    #[test]
    fn the_reservation_comes_from_the_admin_table_with_the_planned_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let values = dir.path().join("helm-prereqs/values");
        std::fs::create_dir_all(&values).unwrap();
        std::fs::write(
            values.join("nico-core.yaml"),
            "nico-api:\n  siteConfig:\n    nicoApiSiteConfig: |\n\
             \x20     [networks.aaa_other]\n      type = \"admin\"\n      prefix = \"10.10.70.0/24\"\n      reserve_first = 5\n\
             \x20     [networks.admin]\n      type = \"admin\"\n      prefix = \"10.10.60.0/24\"\n      reserve_first = 130\n",
        )
            .unwrap();
        let site_def = dir.path().join("site-def.yaml");
        std::fs::write(&site_def, EXAMPLE).unwrap();
        let sd = crate::sitedef::load(&site_def).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def,
            decisions: &dec,
            evidence: None,
        };
        assert_eq!(admin_reserve_first(&ctx).unwrap(), 130);
        match admin_segment(&ctx).unwrap() {
            Outcome::Fail { observed, .. } => {
                assert!(
                    observed.contains("125 usable addresses for 128 hosts"),
                    "{observed}"
                );
            }
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    /// nico-api reads the site TOML merged over the global one, so an admin table in
    /// `configFiles.nicoApiConfig` counts, and a site key wins over the global one.
    #[test]
    fn the_global_config_is_merged_under_the_site_config() {
        let run = |values_text: &str| {
            let dir = tempfile::tempdir().unwrap();
            let values = dir.path().join("helm-prereqs/values");
            std::fs::create_dir_all(&values).unwrap();
            std::fs::write(values.join("nico-core.yaml"), values_text).unwrap();
            let site_def = dir.path().join("site-def.yaml");
            std::fs::write(&site_def, EXAMPLE).unwrap();
            let sd = crate::sitedef::load(&site_def).unwrap();
            let dec = crate::gate::effective_decisions(&sd, Register::builtin());
            let ctx = Ctx {
                sd: &sd,
                site_def_path: &site_def,
                decisions: &dec,
                evidence: None,
            };
            admin_segment(&ctx).unwrap()
        };
        const GLOBAL: &str = "nico-api:\n  configFiles:\n    nicoApiConfig: |\n      [networks.admin]\n      type = \"admin\"\n      prefix = \"10.10.60.0/24\"\n      reserve_first = 130\n";
        match run(GLOBAL) {
            Outcome::Fail { observed, .. } => {
                assert!(observed.contains("125 usable"), "{observed}")
            }
            other => panic!("the global table's reservation counts: {other:?}"),
        }
        let site = format!(
            "{GLOBAL}  siteConfig:\n    nicoApiSiteConfig: |\n      [networks.admin]\n      reserve_first = 5\n"
        );
        match run(&site) {
            Outcome::Pass(observed) => assert!(observed.contains("250 usable"), "{observed}"),
            other => panic!("the site key wins over the global one: {other:?}"),
        }
    }

    /// Without a Core values file a hostInband segment has no table to allocate from; the
    /// admin segment keeps Core's default.
    #[test]
    fn a_missing_values_file_credits_no_host_inband_table() {
        let dir = tempfile::tempdir().unwrap();
        let site_def = dir.path().join("site-def.yaml");
        std::fs::write(&site_def, EXAMPLE).unwrap();
        let sd = crate::sitedef::load(&site_def).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def,
            decisions: &dec,
            evidence: None,
        };
        assert_eq!(admin_reserve_first(&ctx).unwrap(), ADMIN_RESERVED);
        let inband: IpNet = "10.10.72.0/23".parse().unwrap();
        assert!(
            network_reserve_first(&ctx, "hostinband", inband, 1, false)
                .unwrap()
                .is_none()
        );
    }

    /// A readable values file with no `nico-api` section has no network table: the admin
    /// segment keeps Core's default, a hostInband segment has nothing to allocate from.
    #[test]
    fn a_values_file_without_nico_api_has_no_table() {
        let dir = tempfile::tempdir().unwrap();
        let values = dir.path().join("helm-prereqs/values");
        std::fs::create_dir_all(&values).unwrap();
        std::fs::write(values.join("nico-core.yaml"), "unbound:\n  enabled: true\n").unwrap();
        let site_def = dir.path().join("site-def.yaml");
        std::fs::write(&site_def, EXAMPLE).unwrap();
        let sd = crate::sitedef::load(&site_def).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def,
            decisions: &dec,
            evidence: None,
        };
        assert_eq!(admin_reserve_first(&ctx).unwrap(), ADMIN_RESERVED);
        let inband: IpNet = "10.10.72.0/23".parse().unwrap();
        assert!(
            network_reserve_first(&ctx, "hostinband", inband, 1, false)
                .unwrap()
                .is_none()
        );
    }

    /// Core values in the nico-api chart's own layout (`siteConfig` at the top) are refused
    /// here as the loader refuses them, not read as a file with no TOML.
    #[test]
    fn a_subchart_layout_is_refused_by_the_reservation_reader() {
        let dir = tempfile::tempdir().unwrap();
        let values = dir.path().join("helm-prereqs/values");
        std::fs::create_dir_all(&values).unwrap();
        std::fs::write(
            values.join("nico-core.yaml"),
            "siteConfig:\n  nicoApiSiteConfig: |\n    [networks.admin]\n    type = \"admin\"\n    prefix = \"10.10.60.0/24\"\n    reserve_first = 130\n",
        )
        .unwrap();
        let site_def = dir.path().join("site-def.yaml");
        std::fs::write(&site_def, EXAMPLE).unwrap();
        let sd = crate::sitedef::load(&site_def).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def,
            decisions: &dec,
            evidence: None,
        };
        let e = admin_segment(&ctx).unwrap_err();
        assert!(
            format!("{e:#}").contains("siteConfig is at the top level"),
            "{e:#}"
        );
    }

    /// A present `configFiles.nicoApiConfig` of another type is an error, not an absent
    /// global file: the chart renders it as text.
    #[test]
    fn a_non_string_global_config_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let values = dir.path().join("helm-prereqs/values");
        std::fs::create_dir_all(&values).unwrap();
        std::fs::write(
            values.join("nico-core.yaml"),
            "nico-api:\n  configFiles:\n    nicoApiConfig: 42\n  siteConfig:\n    nicoApiSiteConfig: |\n      [networks.admin]\n      type = \"admin\"\n      prefix = \"10.10.60.0/24\"\n      reserve_first = 5\n",
        )
        .unwrap();
        let site_def = dir.path().join("site-def.yaml");
        std::fs::write(&site_def, EXAMPLE).unwrap();
        let sd = crate::sitedef::load(&site_def).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def,
            decisions: &dec,
            evidence: None,
        };
        let e = admin_segment(&ctx).unwrap_err();
        assert!(
            format!("{e:#}").contains("nico-api.configFiles.nicoApiConfig is not a string"),
            "{e:#}"
        );
        let e = collaterals::core_values(&ctx)
            .err()
            .expect("the loader refuses it too");
        assert!(
            format!("{e:#}").contains("configFiles.nicoApiConfig is not a string"),
            "{e:#}"
        );
    }

    /// Core requires the key, so an admin table without it is a tool error, not the default.
    #[test]
    fn an_admin_table_without_a_reservation_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let values = dir.path().join("helm-prereqs/values");
        std::fs::create_dir_all(&values).unwrap();
        std::fs::write(
            values.join("nico-core.yaml"),
            "nico-api:\n  siteConfig:\n    nicoApiSiteConfig: |\n      [networks.admin]\n      type = \"admin\"\n      prefix = \"10.10.60.0/24\"\n",
        )
            .unwrap();
        let site_def = dir.path().join("site-def.yaml");
        std::fs::write(&site_def, EXAMPLE).unwrap();
        let sd = crate::sitedef::load(&site_def).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def,
            decisions: &dec,
            evidence: None,
        };
        let err = admin_segment(&ctx).expect_err("a missing reservation is an error");
        assert!(
            format!("{err:#}").contains("no reserve_first, which nico-api requires"),
            "{err:#}"
        );
    }

    /// A `reserve_first` Core would reject is a tool error for the row, not the default.
    #[test]
    fn an_invalid_reservation_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let values = dir.path().join("helm-prereqs/values");
        std::fs::create_dir_all(&values).unwrap();
        std::fs::write(
            values.join("nico-core.yaml"),
            "nico-api:\n  siteConfig:\n    nicoApiSiteConfig: |\n      [networks.admin]\n      type = \"admin\"\n      reserve_first = \"200\"\n",
        )
            .unwrap();
        let site_def = dir.path().join("site-def.yaml");
        std::fs::write(&site_def, EXAMPLE).unwrap();
        let sd = crate::sitedef::load(&site_def).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def,
            decisions: &dec,
            evidence: None,
        };
        let err = admin_segment(&ctx).expect_err("an invalid reservation is an error");
        assert!(format!("{err:#}").contains("reserve_first"), "{err:#}");
    }

    /// A merge key supplying `nico-api` is read as Helm reads it: the TOML it carries
    /// names the reservation.
    #[test]
    fn a_reservation_behind_a_merge_key_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let values = dir.path().join("helm-prereqs/values");
        std::fs::create_dir_all(&values).unwrap();
        std::fs::write(
            values.join("nico-core.yaml"),
            "base: &b\n  siteConfig:\n    nicoApiSiteConfig: |\n      [networks.admin]\n      type = \"admin\"\n      prefix = \"10.10.60.0/24\"\n      reserve_first = 7\nnico-api:\n  <<: *b\n",
        )
        .unwrap();
        let site_def = dir.path().join("site-def.yaml");
        std::fs::write(&site_def, EXAMPLE).unwrap();
        let sd = crate::sitedef::load(&site_def).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: &site_def,
            decisions: &dec,
            evidence: None,
        };
        assert_eq!(admin_reserve_first(&ctx).unwrap(), 7);
    }

    #[test]
    fn admin_segment_outcomes() {
        struct Case {
            name: &'static str,
            from: &'static str,
            to: &'static str,
            want: fn(&Outcome) -> bool,
            observed_has: &'static str,
        }
        let cases = [
            Case {
                name: "the example fits: /24 for 128 hosts",
                from: "counts: { hosts: 128,",
                to: "counts: { hosts: 128,",
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "250 usable for 128 hosts",
            },
            Case {
                name: "too small fails naming both numbers",
                from: "counts: { hosts: 128,",
                to: "counts: { hosts: 300,",
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "250 usable addresses for 300 hosts",
            },
            Case {
                name: "fits with under 20% headroom warns",
                from: "counts: { hosts: 128,",
                to: "counts: { hosts: 240,",
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "10 spare addresses for 240 hosts",
            },
            Case {
                name: "a zero-DPU fleet needs no admin addresses",
                from: "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
                to: "managed-host-boot-paths: [Zero-DPU hosts]",
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "boots on HostInband, no admin addresses needed",
            },
            Case {
                name: "a fleet NICo flips to NIC mode needs no admin addresses either",
                from: "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
                to: "managed-host-boot-paths: [DPU hosts NICo flips to NIC mode]",
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "boots on HostInband, no admin addresses needed",
            },
            Case {
                name: "a fleet booting from onboard NICs needs no admin addresses either",
                from: "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
                to: "managed-host-boot-paths: [DPU hosts booting from an onboard NIC]",
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "boots on HostInband, no admin addresses needed",
            },
            Case {
                name: "a mixed fleet that does not fit the total only warns",
                from: "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
                to: "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment, Zero-DPU hosts]",
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "for at most 128 hosts",
            },
            Case {
                name: "segment MTU above the path MTU fails",
                from: "pathMtu: 9000",
                to: "pathMtu: 1500",
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "mtu 9000 exceeds pathMtu 1500",
            },
        ];
        for c in cases {
            let o = outcome(c.from, c.to);
            assert!((c.want)(&o), "{}: got {o:?}", c.name);
            let observed = match &o {
                Outcome::Pass(s) | Outcome::Skip(s) => s.as_str(),
                Outcome::Warn { observed, .. } | Outcome::Fail { observed, .. } => {
                    observed.as_str()
                }
            };
            assert!(
                observed.contains(c.observed_has),
                "{}: observed `{observed}`",
                c.name
            );
        }
    }
}

/// VIPs every site's service pool has to hold, whatever the decisions.
const BASE_SERVICE_VIPS: u64 = 4; // api, dhcp, pxe, sshConsole
/// `nico-ntp` and `nico-dns` replicas when the Core values do not say; each gets a VIP.
const DEFAULT_NTP_REPLICAS: u64 = 3;
const DEFAULT_DNS_REPLICAS: u64 = 2;

/// One pool, what it holds and what the site asks of it.
struct Pool {
    /// How the observed clause names it.
    name: &'static str,
    /// The site-def field to widen when it is too small.
    field: &'static str,
    capacity: u64,
    demand: u64,
    /// What the demand counts (`dpus`, `hosts`, `VIPs`).
    unit: &'static str,
    /// The demand is `counts.hosts` while only some host kinds take an address here, so a
    /// shortfall is a warning, not a failure.
    upper_bound: bool,
    /// The demand is a floor of the real need (one per DPU where each DPU needs one per
    /// VPC it carries), so a shortfall warns and asks for a much larger pool.
    floor: bool,
}

/// Every pool the site definition sizes, against the counts it states. The
/// control-plane and loopback rows mirror `build-dpu-install-iso.sh`'s own
/// capacity checks so a site that passes here passes the builder; the ASN pool
/// is the range less what the convention (or `asnLayout`) reserves, one ASN per
/// managed DPU as `[pools.fnn-asn]` hands them out.
fn pools(ctx: &Ctx) -> eyre::Result<Outcome> {
    let sd = ctx.sd;
    let n = &sd.network;
    let controllers = sd.hosts.site_controllers.len() as u64;
    let dpus = u64::from(sd.counts.dpus);
    let hosts = u64::from(sd.counts.hosts);
    let no_dpu = ctx.decided("dpu-in-the-site-controllers", "no DPU");

    let mut vips = BASE_SERVICE_VIPS;
    // The decision when pinned or implied; else the setup command when it runs setup.sh
    // (REST and the observability stack install unless skipped), else setup.sh's default.
    let components = ctx.decision("optional-components");
    let cmd = SetupCommand::parse(&ctx.sd.setup);
    let ticked = |option: &str, by_command: bool| match components {
        Some(_) => ctx.decided("optional-components", option),
        None => !cmd.runs_setup_sh() || by_command,
    };
    // REST as `config.helm-prereqs.rules` reads it: the pin, else the command when it runs
    // setup.sh, else the prerequisites' own `rest.enabled` (another deployer).
    let rest = match components {
        Some(_) => ctx.decided("optional-components", "REST group"),
        None if cmd.runs_setup_sh() => cmd.installs_rest(),
        None => collaterals::helm_prereqs_values(ctx)
            .ok()
            .and_then(|hv| hv.bool("rest.enabled"))
            .unwrap_or(true),
    };
    if rest {
        vips += 2; // REST and Keycloak
    }
    if ticked("Observability stack", cmd.with_observability()) {
        vips += 1;
    }
    // The DPF DPU cluster VIP is a LoadBalancer Service of its own when it lies in the
    // prefix (setup.sh renders `dpu-cluster-vip-service` for it).
    if cmd.runs_setup_sh()
        && cmd.installs_dpf_on_kamaji(&ctx.sd.setup)
        && matches!(cmd.variable("NICO_DPF_METALLB_POOL", &ctx.sd.setup), Resolved::Plain(p) if !p.trim().is_empty())
        && let Resolved::Plain(v) = cmd.variable("NICO_DPF_DPU_CLUSTER_VIP", &ctx.sd.setup)
        && v.parse::<IpAddr>()
            .is_ok_and(|ip| n.forge_service_vip_prefix.contains(&ip))
    {
        vips += 1;
    }
    if n.forge_service_vip_prefix.contains(&n.kubernetes.api_vip) {
        vips += 1;
    }
    // One VIP per nico-ntp and nico-dns replica; the Core values say how many when they load.
    let core = collaterals::core_values_tree(ctx).ok();
    // The built-in unbound takes a VIP: the decision when pinned or implied, else what the
    // Core values say, as `config.helm-prereqs.rules` reads them (the service is on only
    // when `unbound.externalService.enabled` is true; the chart's default is off). Values
    // that do not load keep the VIP counted: the larger demand is the safe one here.
    let builtin_unbound = match ctx.decision("recursive-resolver-for-managed-machines") {
        Some(_) => !ctx.decided("recursive-resolver-for-managed-machines", "External DNS"),
        None => core.as_ref().is_none_or(|c| {
            c.bool("unbound.enabled") == Some(true)
                && c.bool("unbound.externalService.enabled") == Some(true)
        }),
    };
    if builtin_unbound {
        vips += 1;
    }
    let replicas = |svc: &str, default: u64| {
        core.as_ref()
            .and_then(|c| c.u64(&format!("{svc}.replicas")))
            .unwrap_or(default)
    };
    let ntp = replicas("nico-ntp", DEFAULT_NTP_REPLICAS);
    let dns = replicas("nico-dns", DEFAULT_DNS_REPLICAS);
    // A per-pod VIP planned as IPv6 is the IPv6 pool's demand, not this one's.
    let v6_pins = |ips: &[IpAddr]| ips.iter().filter(|ip| ip.is_ipv6()).count() as u64;
    let (ntp_v6, dns_v6) = (v6_pins(&n.service_vips.ntp), v6_pins(&n.service_vips.dns));
    // Operator-written counts: a sum past u64 is a mistake in the values, not a demand.
    let Some(total) = vips
        .checked_add(ntp.saturating_sub(ntp_v6))
        .and_then(|v| v.checked_add(dns.saturating_sub(dns_v6)))
    else {
        return Ok(Outcome::Fail {
            observed: format!(
                "nico-ntp.replicas {ntp} and nico-dns.replicas {dns} are not counts of pods"
            ),
            fix: "set nico-ntp.replicas and nico-dns.replicas to the pods the site runs"
                .to_string(),
        });
    };
    vips = total;

    let range = n.bgp_asn_start..=n.bgp_asn_end;
    let mut reserved: Vec<u32> = vec![n.site_controller_routes_asn()];
    reserved.extend(
        sd.hosts
            .site_controllers
            .iter()
            .map(|c| n.site_controller_asn(c.node_id)),
    );
    // Counted, not enumerated: the range may span the whole 32-bit space.
    let length = if n.bgp_asn_end >= n.bgp_asn_start {
        u64::from(n.bgp_asn_end - n.bgp_asn_start) + 1
    } else {
        0
    };
    let mut distinct = reserved.clone();
    distinct.sort_unstable();
    distinct.dedup();
    let in_range = distinct.iter().filter(|a| range.contains(a)).count() as u64;
    let asn_pool = length.saturating_sub(in_range);

    let mut pools = vec![
        Pool {
            name: "control plane",
            field: "forgeControlPlanePrefix",
            capacity: addresses(&n.forge_control_plane_prefix),
            demand: controllers * 2,
            unit: "addresses (a /31 per site controller)",
            upper_bound: false,
            floor: false,
        },
        Pool {
            name: "service VIPs",
            field: "forgeServiceVipPrefix",
            // MetalLB hands out every address of a pool (the network and broadcast
            // addresses too, unless `avoidBuggyIPs` is set), unlike a Core segment.
            capacity: addresses(&n.forge_service_vip_prefix),
            demand: vips,
            unit: "VIPs",
            upper_bound: false,
            floor: false,
        },
    ];
    // The IPv6 pool holds the DHCPv6 relay VIP and every per-pod VIP planned as IPv6.
    if let Some(p6) = n.forge_service_vip_prefix_v6 {
        pools.push(Pool {
            name: "IPv6 service VIPs",
            field: "forgeServiceVipPrefixV6",
            capacity: addresses(&p6),
            demand: u64::from(n.service_vips.dhcp_v6.is_some()) + ntp_v6 + dns_v6,
            unit: "VIPs (the DHCPv6 relay and the per-pod VIPs planned as IPv6)",
            upper_bound: false,
            floor: false,
        });
    }
    if !no_dpu {
        pools.push(Pool {
            name: "control-plane DPU loopbacks",
            field: "forgeDpuLoopbackPrefix",
            capacity: addresses(&n.forge_dpu_loopback_prefix),
            demand: controllers + 1,
            unit: "addresses (one per control-plane DPU, plus the network)",
            upper_bound: false,
            floor: false,
        });
    }
    // The managed DPUs take one loopback each from the TOML's `[pools.lo-ip]`, a prefix
    // or a list of ranges; the pool is sized when the Core values load and name it.
    let core = collaterals::core_values(ctx).ok();
    // The two IPv4 pools sized here: a prefix of another family, or no CIDR, is a mistake.
    if let Some(c) = core.as_ref() {
        for name in ["lo-ip", "vpc-dpu-lo"] {
            if let Some(p) = pool_prefix_not_ipv4(&c.toml, name) {
                return Ok(Outcome::Fail {
                    observed: format!("[pools.{name}] prefix {p} is not an IPv4 prefix"),
                    fix: format!(
                        "write [pools.{name}] prefix as an IPv4 CIDR (IPv6 loopbacks are [pools.lo-ip-v6])"
                    ),
                });
            }
            // A range entry Core cannot read hands out nothing: named, not left out.
            let faults = pool_range_faults(&c.toml, name);
            if !faults.is_empty() {
                return Ok(Outcome::Fail {
                    observed: faults.join("; "),
                    fix: format!(
                        "write each [pools.{name}] range as IPv4 start and end with start at or below end"
                    ),
                });
            }
        }
    }
    match core.as_ref().map(|c| {
        (
            pool_capacity(&c.toml, "lo-ip"),
            c.toml.get("pools").and_then(|p| p.get("lo-ip")).is_some(),
        )
    }) {
        Some((Some(capacity), _)) => pools.push(Pool {
            name: "managed DPU loopbacks",
            field: "[pools.lo-ip] in the TOML",
            capacity,
            demand: dpus,
            unit: "dpus",
            upper_bound: false,
            floor: false,
        }),
        // Managed DPUs planned and no pool to draw their loopbacks from: Core has nothing
        // to give them at ingestion, which no row above would show.
        Some((None, present)) if dpus > 0 => {
            return Ok(Outcome::Fail {
                observed: format!(
                    "[pools.lo-ip] {} while counts.dpus is {dpus}: the managed DPUs take their loopbacks from it, so Core has none to give them",
                    if present {
                        "names neither prefix nor ranges"
                    } else {
                        "absent from the TOML"
                    }
                ),
                fix: "add [pools.lo-ip] to the Core TOML, a prefix or ranges sized for counts.dpus and clear of the control-plane DPU loopbacks".to_string(),
            });
        }
        _ => {}
    }
    // The ISO builder gives the control-plane DPU at sorted position i the loopback
    // `forgeDpuLoopbackPrefix` network + i (from 1); the managed pool may hand out none of
    // them, whether or not the site definition states `network.pools.dpuLoopback` (the
    // gate's row reads that; this one reads the TOML the allocator reads).
    let mut handed_out: Vec<String> = Vec::new();
    if !no_dpu
        && let Some(spans) = core.as_ref().and_then(|c| pool_spans(&c.toml, "lo-ip"))
        && let IpNet::V4(cp) = n.forge_dpu_loopback_prefix
    {
        let base = u32::from(cp.network());
        for i in 1..=controllers {
            let Some(ip) = u32::try_from(i).ok().and_then(|i| base.checked_add(i)) else {
                break;
            };
            if spans.iter().any(|(a, b)| (*a..=*b).contains(&ip)) {
                handed_out.push(std::net::Ipv4Addr::from(ip).to_string());
            }
        }
    }
    // Each DPU takes one loopback per VPC it carries from `[pools.vpc-dpu-lo]`, but only
    // when the TOML turns `fnn.use_vpc_vrf_loopback` on; otherwise the pool is never read.
    // `counts.dpus` is a floor of that need, so a shortfall warns.
    let mut vpc_lo_clause: Option<String> = None;
    if let Some(c) = core.as_ref() {
        let on = c
            .toml
            .get("fnn")
            .and_then(|f| f.get("use_vpc_vrf_loopback"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);
        match (on, pool_capacity(&c.toml, "vpc-dpu-lo")) {
            (false, _) => {
                vpc_lo_clause = Some(
                    "VPC DPU loopbacks: pool unused (fnn.use_vpc_vrf_loopback off)".to_string(),
                );
            }
            (true, Some(capacity)) => pools.push(Pool {
                name: "VPC DPU loopbacks",
                field: "network.fnn.vpcVrfLoopbackPrefix",
                capacity,
                demand: dpus,
                unit: "dpus (a floor: one per DPU and VPC)",
                upper_bound: false,
                floor: true,
            }),
            (true, None) => {
                vpc_lo_clause = Some(
                    "VPC DPU loopbacks: fnn.use_vpc_vrf_loopback on with no [pools.vpc-dpu-lo]"
                        .to_string(),
                );
            }
        }
    }
    pools.push(Pool {
        name: "DPU ASNs",
        field: "bgpAsnEnd",
        capacity: asn_pool,
        demand: dpus,
        unit: "dpus",
        upper_bound: false,
        floor: false,
    });
    pools.push(Pool {
        name: "BMC segments",
        field: "network.segments.managedHostBmc",
        capacity: n
            .segments
            .managed_host_bmc
            .iter()
            .map(|s| usable(&s.prefix, 1, Some(s.gateway)))
            .fold(0u64, u64::saturating_add),
        demand: hosts,
        unit: "hosts",
        upper_bound: false,
        floor: false,
    });
    let mut hostinband_notes: Vec<String> = Vec::new();
    if !n.segments.host_inband.is_empty() {
        // Only the kinds in `INBAND_KINDS` boot there; the site definition counts hosts
        // without their kind, so in a mixed fleet `counts.hosts` is only an upper bound.
        let kinds = ctx.decision("managed-host-boot-paths");
        let inband = |k: &String| INBAND_KINDS.contains(&k.as_str());
        let any = kinds.is_some_and(|k| k.iter().any(inband));
        let all = kinds.is_some_and(|k| !k.is_empty() && k.iter().all(inband));
        // A fleet with no such kind puts no demand on a spare segment; undecided kinds
        // keep the full count.
        let demand = if kinds.is_some() && !any { 0 } else { hosts };
        // Each segment's Core table keeps `reserve_first` addresses back, as the admin
        // table does. Core allocates from the tables it has: a planned segment with no
        // `hostinband` table for its prefix hands out nothing, whatever the plan says,
        // so it is not counted while the fleet needs the addresses; a spare segment is
        // counted as planned, less the network address alone.
        let mut capacity = 0u64;
        for s in &n.segments.host_inband {
            match network_reserve_first(ctx, "hostinband", s.prefix, 1, false)? {
                // Core keeps back its own table's gateway, not the planned one.
                Some((reserved, gateway)) => {
                    capacity = capacity.saturating_add(usable(
                        &s.prefix,
                        reserved,
                        gateway.or(Some(s.gateway)),
                    ));
                }
                None if demand == 0 => {
                    capacity = capacity.saturating_add(usable(&s.prefix, 1, Some(s.gateway)));
                }
                None => hostinband_notes.push(format!(
                    "hostInband segment {} has no hostinband table with its prefix in the TOML, so Core allocates nothing from it",
                    s.prefix
                )),
            }
        }
        pools.push(Pool {
            name: "hostInband segments",
            field: "network.segments.hostInband",
            capacity,
            demand,
            unit: "hosts",
            upper_bound: any && !all,
            floor: false,
        });
    }

    let mut clauses = Vec::new();
    let mut too_small = Vec::new();
    let mut tight = Vec::new();
    let mut bounded = Vec::new();
    let mut floors = Vec::new();
    for p in &pools {
        // `addresses` saturates for an IPv6 prefix with 64 or more host bits.
        let capacity = if p.capacity == u64::MAX {
            "2^64 or more".to_string()
        } else {
            p.capacity.to_string()
        };
        clauses.push(format!(
            "{}: {capacity} for {} {}",
            p.name, p.demand, p.unit
        ));
        if p.capacity == 0 && p.demand > 0 {
            // An upper bound or a floor still needs one address: a pool a fleet draws from
            // with nothing to hand out fails whatever the exact count.
            too_small.push(p.field);
        } else if p.capacity < p.demand && p.upper_bound {
            bounded.push(p.name);
        } else if p.capacity < p.demand && p.floor {
            floors.push(p.name);
        } else if p.capacity < p.demand {
            too_small.push(p.field);
        } else if p.demand > 0
            && u128::from(p.capacity - p.demand) * 100
                < u128::from(p.demand) * u128::from(HEADROOM_PERCENT)
        {
            tight.push(p.name);
        }
    }
    clauses.extend(hostinband_notes);
    if range.contains(&n.datacenter_asn) && !reserved.contains(&n.datacenter_asn) {
        clauses.push(format!(
            "datacenterAsn {} inside the per-DPU pool",
            n.datacenter_asn
        ));
        too_small.push("bgpAsnStart/bgpAsnEnd or datacenterAsn");
    }
    if let Some(clause) = vpc_lo_clause {
        if clause.contains("with no [pools.vpc-dpu-lo]") {
            too_small.push(
                "the TOML: add [pools.vpc-dpu-lo], derived from network.fnn.vpcVrfLoopbackPrefix",
            );
        }
        clauses.push(clause);
    }

    // The ISO builder gives the control-plane DPU at sorted position i the VPC VRF loopback
    // `vpcVrfLoopbackPrefix` network + i (from 0); once the pool is in use `[pools.vpc-dpu-lo]`
    // may hand out none of them.
    let mut vpc_handed_out: Vec<String> = Vec::new();
    if !no_dpu
        && let Some(fnn) = &n.fnn
        && let IpNet::V4(p) = fnn.vpc_vrf_loopback_prefix
        && let Some(c) = core.as_ref()
        && c.toml
            .get("fnn")
            .and_then(|f| f.get("use_vpc_vrf_loopback"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false)
        && let Some(spans) = pool_spans(&c.toml, "vpc-dpu-lo")
    {
        let base = u32::from(p.network());
        for i in 0..controllers {
            let Some(ip) = u32::try_from(i).ok().and_then(|i| base.checked_add(i)) else {
                break;
            };
            if spans.iter().any(|(a, b)| (*a..=*b).contains(&ip)) {
                vpc_handed_out.push(std::net::Ipv4Addr::from(ip).to_string());
            }
        }
    }

    let mut observed = clauses.join("; ");
    if !vpc_handed_out.is_empty() {
        observed.push_str(&format!(
            "; [pools.vpc-dpu-lo] hands out {}, control-plane DPU VPC loopbacks in network.fnn.vpcVrfLoopbackPrefix {}",
            vpc_handed_out.join(", "),
            n.fnn.as_ref().map(|f| f.vpc_vrf_loopback_prefix.to_string()).unwrap_or_default()
        ));
        return Ok(Outcome::Fail {
            observed,
            fix: format!(
                "start [pools.vpc-dpu-lo] in the TOML after vpcVrfLoopbackPrefix's first {controllers} addresses (the root helm-prereqs example does)"
            ),
        });
    }
    if !handed_out.is_empty() {
        observed.push_str(&format!(
            "; [pools.lo-ip] hands out {}, control-plane DPU loopbacks in forgeDpuLoopbackPrefix {}",
            handed_out.join(", "),
            n.forge_dpu_loopback_prefix
        ));
        return Ok(Outcome::Fail {
            observed,
            fix: format!(
                "move [pools.lo-ip] in the TOML clear of forgeDpuLoopbackPrefix's first {controllers} addresses, or move the prefix{}",
                if too_small.is_empty() {
                    String::new()
                } else {
                    format!("; widen {}", too_small.join(", "))
                }
            ),
        });
    }
    // Core reserves nothing for the Kubernetes API VIP: a pool holding it would hand the
    // address to a managed DPU.
    if let (Some(c), IpAddr::V4(api)) = (core.as_ref(), n.kubernetes.api_vip)
        && let Some(spans) = pool_spans(&c.toml, "lo-ip")
        && spans
            .iter()
            .any(|(a, b)| (*a..=*b).contains(&u32::from(api)))
    {
        return Ok(Outcome::Fail {
            observed: format!(
                "{observed}; [pools.lo-ip] hands out {api}, the Kubernetes API VIP (kubernetes.apiVip)"
            ),
            fix: "move [pools.lo-ip] in the TOML clear of kubernetes.apiVip".to_string(),
        });
    }
    if !too_small.is_empty() {
        return Ok(Outcome::Fail {
            observed,
            fix: format!("widen {}", too_small.join(", ")),
        });
    }
    let mut fix = Vec::new();
    if !bounded.is_empty() {
        fix.push(format!(
            "{} hold fewer than counts.hosts, which includes hosts of kinds that boot \
             elsewhere; confirm the count of hosts that boot there",
            bounded.join(", ")
        ));
    }
    if !tight.is_empty() {
        fix.push(format!(
            "under {HEADROOM_PERCENT}% spare in {}; widen before the fleet grows",
            tight.join(", ")
        ));
    }
    if !floors.is_empty() {
        fix.push(format!(
            "{} hold fewer than one address per DPU, and each DPU needs one per VPC it \
             carries; the prefix is overlay-private and never routed outside the VPC VRFs, \
             so give network.fnn.vpcVrfLoopbackPrefix a /16 or larger",
            floors.join(", ")
        ));
    }
    if !fix.is_empty() {
        return Ok(Outcome::Warn {
            observed,
            fix: fix.join("; "),
        });
    }
    Ok(Outcome::Pass(observed))
}

#[cfg(test)]
mod pools_tests {
    use super::*;
    use crate::fixture::observed;
    use crate::register::Register;

    const EXAMPLE: &str = include_str!("../../examples/site-def.yaml");

    fn outcome(from: &str, to: &str) -> Outcome {
        outcome_all(&[(from, to)])
    }

    fn outcome_all(splices: &[(&str, &str)]) -> Outcome {
        let mut text = EXAMPLE.to_string();
        for (from, to) in splices {
            assert!(
                text.contains(from),
                "splice target `{from}` not in the example"
            );
            text = text.replacen(from, to, 1);
        }
        let sd = crate::sitedef::parse(&text).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: std::path::Path::new("examples/site-def.yaml"),
            decisions: &dec,
            evidence: None,
        };
        pools(&ctx).unwrap()
    }

    /// With `optional-components` unpinned, the REST VIPs follow the command: `--skip-rest`
    /// frees the two the pin would have demanded.
    #[test]
    fn unpinned_components_follow_the_command_for_the_vip_count() {
        let o = outcome_all(&[
            (
                "  optional-components: [REST group]",
                "  # optional-components unpinned",
            ),
            ("--skip-rms", "--skip-rms --skip-rest"),
        ]);
        assert!(
            observed(&o).contains("service VIPs: 32 for 11 VIPs"),
            "{o:?}"
        );
    }

    /// The example's hostInband segment narrowed to a /26, with the Core table Core
    /// allocates from (the example TOML has none: its fleet boots through the DPU).
    const HOSTINBAND_26: &str = "      reserve_first = 2\n\n      [networks.inband]\n      type = \"hostinband\"\n      prefix = \"10.10.72.0/26\"\n      gateway = \"10.10.72.1\"\n      mtu = 9000\n      reserve_first = 1\n";
    fn host_inband_26(kinds: &str) -> Outcome {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "site-def.yaml",
            "prefix: 10.10.72.0/23, gateway: 10.10.72.1",
            "prefix: 10.10.72.0/26, gateway: 10.10.72.1",
        );
        ex.splice(
            "site-def.yaml",
            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
            kinds,
        );
        ex.splice(
            "helm-prereqs/values/nico-core.yaml",
            "      reserve_first = 2\n",
            HOSTINBAND_26,
        );
        ex.run(pools)
    }

    /// The gateway Core keeps back is its own table's, not the planned one: a table gateway
    /// outside the reserved block costs one more address.
    #[test]
    fn a_host_inband_segment_is_sized_with_the_core_tables_gateway() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "site-def.yaml",
            "prefix: 10.10.72.0/23, gateway: 10.10.72.1",
            "prefix: 10.10.72.0/26, gateway: 10.10.72.1",
        );
        ex.splice(
            "site-def.yaml",
            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
            "managed-host-boot-paths: [Zero-DPU hosts]",
        );
        ex.splice(
            "helm-prereqs/values/nico-core.yaml",
            "      reserve_first = 2\n",
            &HOSTINBAND_26.replace(
                "gateway = \"10.10.72.1\"\n      mtu = 9000\n      reserve_first = 1\n",
                "gateway = \"10.10.72.2\"\n      mtu = 9000\n      reserve_first = 2\n",
            ),
        );
        let o = ex.run(pools);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("hostInband segments: 60 for 128 hosts")),
            "{o:?}"
        );
    }

    /// A fleet that boots on HostInband needs the segment for every host.
    #[test]
    fn a_host_inband_segment_too_small_for_an_inband_fleet_fails() {
        let o = host_inband_26("managed-host-boot-paths: [Zero-DPU hosts]");
        match &o {
            Outcome::Fail { observed, fix } => {
                assert!(
                    observed.contains("hostInband segments: 61 for 128 hosts"),
                    "{observed}"
                );
                assert!(fix.contains("network.segments.hostInband"), "{fix}");
            }
            other => panic!("expected a failure: {other:?}"),
        }
    }

    /// `counts.hosts` counts every kind; in a mixed fleet only some boot on HostInband, so a
    /// segment below the total is a warning that asks for the per-kind count, not a failure.
    #[test]
    fn a_host_inband_shortfall_in_a_mixed_fleet_only_warns() {
        let o = host_inband_26(
            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment, Zero-DPU hosts]",
        );
        match &o {
            Outcome::Warn { observed, fix } => {
                assert!(
                    observed.contains("hostInband segments: 61 for 128 hosts"),
                    "{observed}"
                );
                assert!(
                    fix.contains("hostInband segments hold fewer than counts.hosts"),
                    "{fix}"
                );
            }
            other => panic!("expected a warning: {other:?}"),
        }
    }

    /// Replica counts are operator input: a sum past u64 fails the row, not the tool.
    #[test]
    fn a_replica_count_past_u64_fails_the_pool_row() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "helm-prereqs/values/nico-core.yaml",
            "nico-dns:\n",
            "nico-dns:\n  replicas: 18446744073709551615\n",
        );
        let o = ex.run(pools);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("nico-dns.replicas 18446744073709551615 are not counts of pods")),
            "{o:?}"
        );
    }

    /// Core reserves nothing for the Kubernetes API VIP: a `[pools.lo-ip]` holding it fails,
    /// whether or not the site definition states the pool.
    #[test]
    fn a_loopback_pool_holding_the_api_vip_fails() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "site-def.yaml",
            "apiVip: 10.10.126.193",
            "apiVip: 10.10.62.7",
        );
        ex.splice(
            "site-def.yaml",
            "    dpuLoopback: { prefix: 10.10.62.0/24 }",
            "",
        );
        let o = ex.run(pools);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("[pools.lo-ip] hands out 10.10.62.7, the Kubernetes API VIP")),
            "{o:?}"
        );
    }

    /// setup.sh renders the DPF cluster VIP Service; another deployer's site keeps the
    /// variables without that Service, so the VIP is not counted.
    #[test]
    fn the_dpf_cluster_vip_counts_only_when_setup_sh_runs() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "site-def.yaml",
            "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
            "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    NICO_DPF_METALLB_POOL: vip-pool-internal",
        );
        ex.splice(
            "site-def.yaml",
            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
            "command: python3 tools/deploy.py --site dc1",
        );
        let o = ex.run(pools);
        assert!(
            matches!(&o, Outcome::Pass(observed) if observed.contains("service VIPs: 32 for 13 VIPs")),
            "{o:?}"
        );
    }

    /// A per-pod VIP planned as IPv6 is the IPv6 pool's demand, not the IPv4 pool's.
    #[test]
    fn per_pod_vips_are_charged_to_the_pool_of_their_family() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "site-def.yaml",
            "  # forgeServiceVipPrefixV6: fd00:10:10:126::/64",
            "  forgeServiceVipPrefixV6: fd00:10:10:126::/64",
        )
        .splice(
            "site-def.yaml",
            "dns: [10.10.126.195, 10.10.126.196]",
            "dns: [fd00:10:10:126::195, fd00:10:10:126::196]",
        );
        let o = ex.run(pools);
        assert!(
            matches!(&o, Outcome::Pass(observed)
                if observed.contains("service VIPs: 32 for 11 VIPs")
                    && observed.contains("IPv6 service VIPs: 2^64 or more for 2 VIPs")),
            "{o:?}"
        );
    }

    /// The IPv6 pool is sized for the one IPv6 Service, nico-dhcp's DHCPv6 relay; a /64
    /// saturates the count and is reported as such.
    #[test]
    fn an_ipv6_service_pool_is_sized_for_the_relay_vip() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "site-def.yaml",
            "  # forgeServiceVipPrefixV6: fd00:10:10:126::/64",
            "  forgeServiceVipPrefixV6: fd00:10:10:126::/64",
        )
        .splice(
            "site-def.yaml",
            "    # dhcpV6: fd00:10:10:126::194",
            "    dhcpV6: fd00:10:10:126::194",
        );
        let o = ex.run(pools);
        assert!(
            matches!(&o, Outcome::Pass(observed)
                if observed.contains("IPv6 service VIPs: 2^64 or more for 1 VIPs (the DHCPv6 relay")),
            "{o:?}"
        );
    }

    #[test]
    fn pool_outcomes() {
        struct Case {
            name: &'static str,
            from: &'static str,
            to: &'static str,
            want: fn(&Outcome) -> bool,
            observed_has: &'static str,
            fix_has: &'static str,
        }
        let cases = [
            Case {
                name: "the example holds its own counts",
                from: "counts: { hosts: 128, dpus: 128,",
                to: "counts: { hosts: 128, dpus: 128,",
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "DPU ASNs: 197 for 128 dpus",
                fix_has: "",
            },
            Case {
                name: "more DPUs than the ASN pool fails the ASN row",
                from: "counts: { hosts: 128, dpus: 128,",
                to: "counts: { hosts: 128, dpus: 200,",
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "DPU ASNs: 197 for 200 dpus",
                fix_has: "widen bgpAsnEnd",
            },
            Case {
                name: "the datacenter ASN inside the per-DPU pool fails",
                from: "datacenterAsn: 65034",
                to: "datacenterAsn: 4244766900",
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "datacenterAsn 4244766900 inside the per-DPU pool",
                fix_has: "datacenterAsn",
            },
            Case {
                name: "the service VIP pool counts every address, as MetalLB allocates",
                from: "counts: { hosts: 128, dpus: 128,",
                to: "counts: { hosts: 128, dpus: 128,",
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "service VIPs: 32 for 13 VIPs",
                fix_has: "",
            },
            Case {
                name: "the DPF cluster VIP counts when setup.sh renders its Service",
                from: "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                to: "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    NICO_DPF_METALLB_POOL: vip-pool-internal",
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "service VIPs: 32 for 14 VIPs",
                fix_has: "",
            },
            Case {
                name: "the DPF cluster VIP does not count with an existing DPU cluster",
                from: "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                to: "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    NICO_DPF_METALLB_POOL: vip-pool-internal\n    NICO_DPF_EXISTING_CLUSTER_KUBECONFIG: ~/.kube/dpu-cluster",
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "service VIPs: 32 for 13 VIPs",
                fix_has: "",
            },
            Case {
                name: "a hostInband segment is spare when no kind in the fleet boots there",
                from: "prefix: 10.10.72.0/23, gateway: 10.10.72.1",
                to: "prefix: 10.10.72.0/26, gateway: 10.10.72.1",
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "hostInband segments: 61 for 0 hosts",
                fix_has: "",
            },
            Case {
                name: "no managed DPUs passes with zero demand",
                from: "counts: { hosts: 128, dpus: 128,",
                to: "counts: { hosts: 128, dpus: 0,",
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "DPU ASNs: 197 for 0 dpus",
                fix_has: "",
            },
            Case {
                name: "a control-plane prefix without a /31 per controller fails",
                from: "forgeControlPlanePrefix: 10.10.248.88/29",
                to: "forgeControlPlanePrefix: 10.10.248.88/30",
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "control plane: 4 for 6 addresses",
                fix_has: "widen forgeControlPlanePrefix",
            },
            Case {
                name: "a fleet near the BMC capacity warns",
                from: "counts: { hosts: 128, dpus: 128,",
                to: "counts: { hosts: 240, dpus: 128,",
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "BMC segments: 250 for 240 hosts",
                fix_has: "BMC segments",
            },
        ];
        for c in cases {
            let o = outcome(c.from, c.to);
            assert!((c.want)(&o), "{}: got {o:?}", c.name);
            let obs = observed(&o);
            assert!(obs.contains(c.observed_has), "{}: observed `{obs}`", c.name);
            if let Outcome::Fail { fix, .. } | Outcome::Warn { fix, .. } = &o {
                assert!(fix.contains(c.fix_has), "{}: fix `{fix}`", c.name);
            }
        }
    }
}

/// `_dpf_site_enabled` of `helm-prereqs/setup.sh` over the values file's text: the value
/// after the first `=` of the first `enabled` line under a line that is exactly `[dpf]`, up
/// to the next whitespace; `None` where the script prints `absent`. A header with a
/// trailing comment is not a header to the script, so an `enabled` under it does not count,
/// and a `[dpf]` in the global TOML (`configFiles.nicoApiConfig`) is read before the site's.
fn setup_sh_dpf_enabled(text: &str) -> Option<String> {
    let mut in_dpf = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') && !t[1..t.len() - 1].contains(']') {
            in_dpf = t == "[dpf]";
            continue;
        }
        if in_dpf
            && let Some(rest) = t.strip_prefix("enabled")
            && let Some(value) = rest.trim_start().strip_prefix('=')
        {
            return Some(
                value
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_string(),
            );
        }
    }
    None
}

/// What the values flags of the setup command say about the collaterals, shared by the
/// setup rows: the problems and warnings `config.setup.command` reports, and whether the
/// Core collateral is not, or is not verified as, the file setup.sh reads (its contents
/// then predict nothing about what setup does).
struct ValuesFlags {
    problems: Vec<String>,
    warnings: Vec<String>,
    core_values_unverified: bool,
}

fn values_flags(ctx: &Ctx, cmd: &SetupCommand) -> ValuesFlags {
    let mut problems: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let c = &ctx.sd.collaterals;
    // A `cd` anywhere on the line, an inner `bash -c` string included.
    let changes_dir = cmd.changes_dir();
    // Without the switch, setup.sh reads its own file under its directory. With the script
    // named by an absolute path that file is known and compared by identity; otherwise the
    // collateral cannot be confirmed as the file setup.sh reads and is reported unverified.
    // The script word is the one of the command that runs setup.sh, as `SetupCommand`
    // selects it, not a guard's or a wrapper operand's.
    let default_path = |name: &str| -> Option<std::path::PathBuf> {
        cmd.script
            .as_deref()
            .and_then(|s| std::path::Path::new(s).parent())
            .filter(|d| d.is_absolute())
            .map(|d| d.join("values").join(name))
    };
    // `--core-values` names a file not present here: the collateral stands in for it
    // unverified, so a scan of its text is not setup.sh's.
    let mut core_values_unverified = false;
    for (flag, given, expands, collateral, default, applies) in [
        (
            "--core-values",
            &cmd.core_values,
            cmd.core_values_expands,
            Some(c.core_values.as_path()),
            default_path("nico-core.yaml"),
            cmd.installs_core(),
        ),
        (
            "--metallb-config",
            &cmd.metallb_config,
            cmd.metallb_config_expands,
            c.metallb_config.as_deref(),
            default_path("metallb-config.yaml"),
            true,
        ),
    ] {
        if given.is_none() && applies && collateral.is_none() {
            // setup.sh applies its default file all the same; without a collateral nothing
            // here reads it.
            problems.push(format!(
                "{flag} omitted and collaterals names no file: setup.sh applies its default values/{} unchecked; add the collateral, or name another file",
                if flag == "--core-values" { "nico-core.yaml" } else { "metallb-config.yaml" }
            ));
            continue;
        }
        if given.is_none()
            && applies
            && let Some(collateral) = collateral
        {
            match &default {
                Some(d) => match (d.canonicalize(), ctx.resolve(collateral).canonicalize()) {
                    (Ok(a), Ok(b)) if a == b => {}
                    (Ok(_), Ok(_)) => {
                        problems.push(format!(
                            "{flag} omitted: setup.sh reads {}, which is not the collateral {}",
                            d.display(),
                            collateral.display()
                        ));
                        // The collateral's contents say nothing about what setup.sh reads.
                        core_values_unverified |= flag == "--core-values";
                    }
                    _ => {
                        warnings.push(format!(
                            "{flag} omitted: setup.sh would read {}, which is not present here, so the collateral {} is not verified as the file it reads",
                            d.display(),
                            collateral.display()
                        ));
                        core_values_unverified |= flag == "--core-values";
                    }
                },
                None => {
                    warnings.push(format!(
                        "{flag} omitted: setup.sh reads its default values/{} relative to its own directory, which the command does not fix, so the collateral {} is not verified as that file",
                        if flag == "--core-values" { "nico-core.yaml" } else { "metallb-config.yaml" },
                        collateral.display()
                    ));
                    core_values_unverified |= flag == "--core-values";
                }
            }
            continue;
        }
        // Compared by trailing components with `./` dropped from both, so
        // `--core-values ./values/nico-core.yaml` matches `./helm-prereqs/values/nico-core.yaml`.
        // Only the named components count (`./`, `../` and a leading `/` are where the
        // command runs from, not which file it names); either may be the longer path.
        fn names(p: &std::path::Path) -> Option<Vec<&std::ffi::OsStr>> {
            let mut out = Vec::new();
            for c in p.components() {
                match c {
                    std::path::Component::Normal(n) => out.push(n),
                    // `values/../nico-core.yaml` names the file beside `values`, not in it;
                    // a leading `..` names a directory this comparison does not know.
                    std::path::Component::ParentDir => {
                        out.pop()?;
                    }
                    _ => {}
                }
            }
            Some(out)
        }
        // The file an operand names when the line fixes it: setup.sh changes into its own
        // directory before it reads a relative operand, so with the script named by an
        // absolute path the operand names one file, as an absolute operand does.
        let anchored = |given: &str| -> Option<std::path::PathBuf> {
            let given_path = std::path::Path::new(given);
            if given_path.is_absolute() {
                return Some(given_path.to_path_buf());
            }
            cmd.script
                .as_deref()
                .and_then(|s| std::path::Path::new(s).parent())
                .filter(|d| d.is_absolute())
                .map(|d| d.join(given_path))
        };
        // Whether the operand names the collateral: by identity when the line fixes the
        // file (two files of one name in different places do not match), decided when the
        // file can be found and `None` when it cannot; else by trailing components.
        let names_it = |given: &str, collateral: &std::path::Path| -> Option<bool> {
            if let Some(a) = anchored(given) {
                return match (a.canonicalize(), ctx.resolve(collateral).canonicalize()) {
                    (Ok(a), Ok(b)) => Some(a == b),
                    _ => None,
                };
            }
            let (g, c) = (names(std::path::Path::new(given))?, names(collateral)?);
            // Different file names are different files. With the same name, setup.sh reads
            // a relative operand from its own directory, `helm-prereqs/` in the repository:
            // the collateral is that file when its path ends with `helm-prereqs/<operand>`;
            // otherwise which file the operand names is not known from here.
            if g.last() != c.last() {
                return Some(false);
            }
            // Relative to the script's own directory: the one the invocation names when it
            // has one (`./other/setup.sh` reads from `other/`), else `helm-prereqs/`, where
            // setup.sh lives in the repository and a bare `./setup.sh` is run from.
            let script_dir: Vec<&std::ffi::OsStr> = match cmd
                .script
                .as_deref()
                .and_then(|s| std::path::Path::new(s).parent())
            {
                Some(dir) => names(dir)?,
                None => Vec::new(),
            };
            let mut anchored_operand = if script_dir.is_empty() {
                vec![std::ffi::OsStr::new("helm-prereqs")]
            } else {
                script_dir
            };
            anchored_operand.extend(g.iter().copied());
            (c.len() >= anchored_operand.len()
                && c[c.len() - anchored_operand.len()..] == anchored_operand[..])
                .then_some(true)
        };
        match (given, collateral) {
            // A collateral the plan does not name is missing whatever the operand says.
            (Some(given), None) => problems.push(format!(
                "{flag} {given} given, collaterals names no such file"
            )),
            // An operand the shell would still expand; a quoted `$` is a path character.
            (Some(given), _) if expands => {
                warnings.push(format!(
                    "{flag} {given} cannot be read here, so the collateral is not verified as the file setup.sh reads; name the file, or set the variable it \
                     refers to as a plain value"
                ));
                // The file setup.sh will read is unknown, so the collateral stands in unverified.
                core_values_unverified |= flag == "--core-values";
            }
            // setup.sh takes the last `{flag}` it is given: a word of the command not
            // readable here may hold another one, so the readable operand is not known
            // to be the file it reads; the collateral stands in unverified.
            (Some(given), Some(collateral))
                if names_it(given, collateral) == Some(false) && !cmd.unexpanded.is_empty() =>
            {
                warnings.push(format!(
                    "{flag} {given} is not the collateral {}, and the command has words not readable here ({}) that may name another file, so the file setup.sh reads is not verified",
                    collateral.display(),
                    cmd.unexpanded.join(" ")
                ));
                core_values_unverified |= flag == "--core-values";
            }
            (Some(given), Some(collateral)) if names_it(given, collateral) == Some(false) => {
                problems.push(format!(
                    "{flag} {given} is not the collateral {}",
                    collateral.display()
                ));
                // The collateral's contents say nothing about what setup.sh will read.
                core_values_unverified |= flag == "--core-values";
            }
            (Some(given), Some(collateral)) if names_it(given, collateral).is_none() => {
                warnings.push(format!(
                    "{flag} {given} names a file that is not present here, so the collateral {} is not verified as the file setup.sh reads",
                    collateral.display()
                ));
                core_values_unverified |= flag == "--core-values";
            }
            // A relative operand after a `cd` names a file where the command ends up, which
            // the trailing-component match cannot see; a line that fixes the file (the
            // script by an absolute path) has settled it above.
            (Some(given), Some(_)) if changes_dir && anchored(given).is_none() => {
                warnings.push(format!(
                    "{flag} {given} is relative and the command changes directory; the file it names is not verified"
                ));
                core_values_unverified |= flag == "--core-values";
            }
            _ => {}
        }
    }
    ValuesFlags {
        problems,
        warnings,
        core_values_unverified,
    }
}

/// The `--skip-*`, `--install-*` and `--with-*` switches against the decisions that
/// are pinned or implied. A decision that is neither is left to
/// `config.derived.decisions`, which reads it from this very command.
fn setup_command(ctx: &Ctx) -> eyre::Result<Outcome> {
    let cmd = SetupCommand::parse(&ctx.sd.setup);
    if !cmd.runs_setup_sh() {
        return Ok(not_setup_sh(&cmd));
    }
    let mut problems: Vec<String> = Vec::new();
    let mut unpinned: Vec<&str> = Vec::new();

    // Each component's effective state (switch or variable, as setup.sh resolves them)
    // against the decision; the message names what setup.sh will do and what was decided.
    let ticked = |id: &str, option: &str| ctx.decided(id, option);
    let compare =
        |problems: &mut Vec<String>, what: &str, effective: bool, expected: bool, why: &str| {
            if effective != expected {
                problems.push(format!(
                    "{what} {} by setup.command/env, {why} says {}",
                    if effective { "on" } else { "off" },
                    if expected { "on" } else { "off" }
                ));
            }
        };

    // A word after setup.sh this tool cannot read (`$FLAGS` from a secret) may carry any
    // switch: a disagreement read from the rest of the line is then not certain.
    let mut component_problems: Vec<String> = Vec::new();
    match ctx.decision("optional-components") {
        Some(_) => {
            // An external RMS is in the components and installed elsewhere, so the
            // switch is held to the `rms` decision when it is pinned or implied.
            let (in_cluster, why) = match ctx.decision("rms") {
                Some(_) => (ticked("rms", "In-cluster nv-rms"), "rms"),
                None => (ticked("optional-components", "RMS"), "optional-components"),
            };
            compare(
                &mut component_problems,
                "RMS",
                cmd.installs_rms(),
                in_cluster,
                why,
            );
            compare(
                &mut component_problems,
                "REST",
                cmd.installs_rest(),
                ticked("optional-components", "REST group"),
                "optional-components",
            );
            compare(
                &mut component_problems,
                "observability",
                cmd.with_observability(),
                ticked("optional-components", "Observability stack"),
                "optional-components",
            );
            compare(
                &mut component_problems,
                "Contour",
                cmd.installs_contour(),
                ticked("optional-components", "Contour ingress"),
                "optional-components",
            );
            if ticked("optional-components", "Site overlay") != cmd.site_overlay.is_some() {
                component_problems
                    .push("--site-overlay disagrees with optional-components".to_string());
            }
        }
        None => unpinned.push("optional-components"),
    }
    match ctx.decision("dpf") {
        Some(_) => compare(
            &mut component_problems,
            "DPF",
            cmd.installs_dpf(),
            ticked("dpf", "Install"),
            "dpf",
        ),
        None => unpinned.push("dpf"),
    }
    // setup.sh's Vault-free preflight (check-vault-free.py) runs when Core is deployed
    // without Vault and refuses a Core that still reaches Vault: a credential store of
    // Vault KV (the decision when pinned or implied, else a `[secrets] writer` other than
    // postgres, absent included), or a `backends` list that is omitted (Core defaults it to
    // ["vault"]) or names vault.
    // Reported below, once the values file the command names is known to be the collateral.
    let mut vault_free: Vec<String> = Vec::new();
    if cmd.installs_core() && !cmd.installs_vault() {
        let toml = collaterals::core_toml(ctx).ok().map(|(_, t)| t);
        let vault_store = match ctx.decision("credential-store") {
            Some(_) => ctx.decided("credential-store", "Vault KV"),
            None => toml.as_ref().is_some_and(|t| {
                collaterals::toml_str(t, "secrets.writer").is_none_or(|w| w != "postgres")
            }),
        };
        if vault_store {
            vault_free.push(
                "Vault off by setup.command/env (--skip-vault) while the credential store is Vault KV: setup.sh's Vault-free preflight refuses a [secrets] writer of vault"
                    .to_string(),
            );
        }
        let backends = toml
            .as_ref()
            .and_then(|t| t.get("secrets"))
            .and_then(|s| s.get("backends"))
            .and_then(toml::Value::as_array);
        let reads_vault = match backends {
            None => true,
            Some(list) => list
                .iter()
                .any(|b| b.as_str().is_some_and(|b| b.eq_ignore_ascii_case("vault"))),
        };
        if toml.is_some() && reads_vault {
            vault_free.push(format!(
                "Vault off by setup.command/env (--skip-vault) while [secrets] backends {}: setup.sh's Vault-free preflight refuses a read chain that reaches Vault; set backends = [\"postgres\"]",
                if backends.is_none() {
                    "is omitted (Core defaults it to [\"vault\"])".to_string()
                } else {
                    "lists vault".to_string()
                }
            ));
        }
    }
    // The command decides `dpf` when nothing pins it, so the comparison above cannot see a
    // TOML that writes DPF deployments the skipped install never deploys.
    let mut warnings: Vec<String> = Vec::new();
    if !cmd.installs_dpf()
        && let Ok(core) = collaterals::core_values(ctx)
        && let Some(deployments) = core
            .toml
            .get("dpf")
            .and_then(|d| d.get("deployments"))
            .and_then(toml::Value::as_table)
        && !deployments.is_empty()
    {
        warnings.push(format!(
            "DPF skipped by setup.command/env while the TOML carries [dpf.deployments.*], which \
             stay undeployed: {}",
            deployments.keys().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    match ctx.decision("rms") {
        Some(_) => compare(
            &mut component_problems,
            "RMS",
            cmd.installs_rms(),
            ticked("rms", "In-cluster nv-rms"),
            "rms",
        ),
        None => unpinned.push("rms"),
    }
    match ctx.decision("observability") {
        Some(_) => compare(
            &mut component_problems,
            "observability",
            cmd.with_observability(),
            ticked("observability", "Full local stack"),
            "observability",
        ),
        None => unpinned.push("observability"),
    }
    // Every component comparison at once: certain with a wholly readable command, else a
    // warning naming the word that may change it.
    if cmd.unexpanded.is_empty() {
        problems.extend(component_problems);
    } else {
        let unreadable = cmd.unexpanded.join(" ");
        warnings.extend(component_problems.into_iter().map(|p| {
            format!(
                "{p}; `{unreadable}` cannot be read here and may carry the switch that changes it"
            )
        }));
        // Agreement with the readable switches settles nothing while a word is unread.
        warnings.push(format!(
            "`{unreadable}` cannot be read here, so the switches it carries are not compared"
        ));
    }

    let flags = values_flags(ctx, &cmd);
    problems.extend(flags.problems);
    warnings.extend(flags.warnings);
    let core_values_unverified = flags.core_values_unverified;

    // The Vault-free preflight reads the values file the command names: a collateral not
    // verified as that file predicts nothing.
    if !vault_free.is_empty() {
        if core_values_unverified {
            warnings.push(
                "the command installs Core without Vault, and setup.sh's Vault-free preflight reads the values file the command names or setup.sh's default, which is not present here, so the collateral's [secrets] is not verified as that file"
                    .to_string(),
            );
        } else if !cmd.unexpanded.is_empty() {
            // A word this tool cannot read may skip Core or install Vault, and the
            // preflight with it.
            let unreadable = cmd.unexpanded.join(" ");
            warnings.extend(vault_free.into_iter().map(|p| {
                format!(
                    "{p}; `{unreadable}` cannot be read here and may skip Core or install Vault"
                )
            }));
        } else {
            problems.extend(vault_free);
        }
    }
    // setup.sh installs the DPF prerequisites, then refuses to install Core from explicit
    // values whose `[dpf]` block does not say `enabled = true` (its default file has the
    // block commented and is uncommented in place).
    if cmd.installs_dpf()
        && cmd.installs_core()
        && cmd.core_values.is_some()
        && core_values_unverified
    {
        warnings.push(
            "the command installs DPF and Core from --core-values, whose file is not present here, so setup.sh's scan of its [dpf] table for `enabled = true` is not verified against the collateral"
                .to_string(),
        );
    } else if cmd.installs_dpf()
        && cmd.installs_core()
        && cmd.core_values.is_some()
        && let Ok(core) = collaterals::core_values(ctx)
    {
        // setup.sh scans the whole values file's text, not the parsed TOML: the first
        // `enabled =` under a line that is exactly `[dpf]`, wherever in the file.
        let read = setup_sh_dpf_enabled(&core.values_text);
        if read.as_deref() != Some("true") {
            let msg = format!(
                "the command installs DPF and Core from --core-values, but setup.sh's scan of the values file reads the [dpf] table's enabled as {}; it needs `[dpf]` alone on its line and `enabled = true` as the first such line under it, or setup.sh stops before Core",
                read.as_deref().unwrap_or("absent")
            );
            // A word this tool cannot read may skip DPF or Core, and the scan with them.
            if cmd.unexpanded.is_empty() {
                problems.push(msg);
            } else {
                warnings.push(format!(
                    "{msg}; `{}` cannot be read here and may skip DPF or Core",
                    cmd.unexpanded.join(" ")
                ));
            }
        }
    }
    let mut observed = if cmd.switches.is_empty() {
        "no switches".to_string()
    } else {
        format!("switches {}", cmd.switches.join(" "))
    };
    if !unpinned.is_empty() {
        observed.push_str(&format!("; not pinned: {}", unpinned.join(", ")));
    }
    if problems.is_empty() && warnings.is_empty() {
        return Ok(Outcome::Pass(observed));
    }
    if problems.is_empty() {
        // Each warning gets its own remedy: an unverified file is fixed by naming it, a
        // word this tool cannot read by writing it out, a skipped deployment by installing
        // DPF or dropping the deployments.
        let mut fixes: Vec<&str> = Vec::new();
        if warnings.iter().any(|w| w.contains("not verified")) {
            fixes.push(
                "name the values file by a path preflight can verify, or run setup.sh by its absolute path",
            );
        }
        if warnings.iter().any(|w| w.contains("cannot be read here")) {
            fixes.push(
                "write the words the command passes setup.sh literally, or set the variable they come from as a plain value",
            );
        }
        if warnings.iter().any(|w| w.contains("stay undeployed")) {
            fixes.push("install DPF, or drop the deployments from the TOML");
        }
        return Ok(Outcome::Warn {
            observed: format!("{observed}; {}", warnings.join("; ")),
            fix: fixes.join("; "),
        });
    }
    problems.dedup();
    Ok(Outcome::Fail {
        observed: format!("{observed}; {}", problems.join("; ")),
        fix: "edit setup.command, or the decision it disagrees with".to_string(),
    })
}

/// Why the two setup rows skip when `setup.command` runs something else.
const NOT_SETUP_SH: &str = "the command does not run setup.sh; another tool deploys the site";

/// The outcome of a setup row for a command that does not run setup.sh as far as this tool
/// reads it: a skip for another deployer, a warning when the invocation itself is a string
/// this tool cannot read.
fn not_setup_sh(cmd: &SetupCommand) -> Outcome {
    if cmd.unknown_invocation {
        Outcome::Warn {
            observed: "the command runs a `bash -c` string from a value this tool cannot read, so whether it runs setup.sh, and with what, is not verified".to_string(),
            fix: "write the command out, or set the variable it refers to as a plain value in setup.env".to_string(),
        }
    } else {
        Outcome::Skip(NOT_SETUP_SH.to_string())
    }
}

/// `setup.sh`'s default for the DPF operator image repository (`${NICO_DPF_IMAGE_REPO:-...}`),
/// used when the variable is unset or empty.
pub(in crate::checklists) const DPF_IMAGE_REPO_DEFAULT: &str = "nvcr.io/nvidia/doca/dpf-system";

/// `setup.sh`'s defaults for the Argo CD helm repository URLs, when the variables are unset or
/// empty (`${VAR:-...}`).
pub(in crate::checklists) const DPF_HELM_REPO_DEFAULTS: [(&str, &str); 3] = [
    (
        "NICO_DPF_HELM_REPO_CARBIDE",
        "https://helm.ngc.nvidia.com/0837451325059433/carbide-dev",
    ),
    ("NICO_DPF_HELM_REPO_OCI", "nvcr.io/nvidia/doca"),
    (
        "NICO_DPF_HELM_REPO_HTTPS",
        "https://helm.ngc.nvidia.com/nvidia/doca",
    ),
];

/// The variables `setup.sh` needs for what the command installs, the image tags against
/// `versions`, and the DPF helm repositories against the TOML.
fn setup_env(ctx: &Ctx) -> eyre::Result<Outcome> {
    let setup = &ctx.sd.setup;
    let cmd = SetupCommand::parse(setup);
    if !cmd.runs_setup_sh() {
        return Ok(not_setup_sh(&cmd));
    }
    let v = &ctx.sd.versions;
    // `setup.sh` treats an empty value as unset (`${VAR:-default}`), so an empty value is
    // neither present nor a value to compare.
    let plain = |name: &str| match cmd.variable(name, setup) {
        Resolved::Plain(s) if !s.is_empty() => Some(s),
        _ => None,
    };
    let present = |name: &str| {
        !matches!(
            cmd.variable(name, setup),
            Resolved::Absent | Resolved::Plain("")
        )
    };
    // A shell expression on the command line (`"${SITE_IFACE:-}"`) may well expand to
    // nothing at run time: present as far as this check can see, so it is said, not passed.
    let unverified = |name: &str| matches!(cmd.variable(name, setup), Resolved::Expression);

    let mut required: Vec<&str> = Vec::new();
    if cmd.installs_core() || cmd.installs_rest() {
        required.push("NICO_IMAGE_REGISTRY");
    }
    if cmd.installs_core() {
        required.push("NICO_CORE_IMAGE_TAG");
    }
    if cmd.installs_rest() {
        required.push("NICO_REST_IMAGE_TAG");
    }
    if cmd.installs_rms() {
        required.push("NICO_RMS_IMAGE_TAG");
    }
    if cmd.installs_dpf_on_kamaji(setup) {
        required.extend(["NICO_DPF_DPU_INTERFACE", "NICO_DPF_DPU_CLUSTER_VIP"]);
    } else if cmd.installs_dpf() {
        required.push("NICO_DPF_EXISTING_CLUSTER_KUBECONFIG");
    }
    if ctx.decided("registry-authentication", "Credentialed pulls") {
        required.push("REGISTRY_PULL_SECRET");
    }
    let mut problems: Vec<String> = required
        .iter()
        .filter(|name| !present(name))
        .map(|name| format!("{name} not set"))
        .collect();
    let mut warnings: Vec<String> = required
        .iter()
        .filter(|name| unverified(name))
        .map(|name| {
            format!("{name} is a shell expression on the command line, so whether it is set at run time is not verified here")
        })
        .collect();
    // A word this tool cannot read may skip the component a variable serves: a missing
    // one is then not certain, and a complete set settles nothing either.
    if !cmd.unexpanded.is_empty() {
        let unreadable = cmd.unexpanded.join(" ");
        warnings.extend(problems.drain(..).map(|p| {
            format!("{p}; `{unreadable}` cannot be read here and may skip the component the variable serves")
        }));
        warnings.push(format!(
            "`{unreadable}` cannot be read here, so which variables setup.sh needs is not settled"
        ));
    }

    // The DPU cluster VIP is a LoadBalancer Service of its own (`dpu-cluster-vip-service`),
    // so it needs an address no planned Service VIP holds. A word this tool cannot read
    // may skip DPF, and the Service with it: the findings are then not certain.
    let mut dpf_vip: Vec<String> = Vec::new();
    if cmd.installs_dpf_on_kamaji(setup)
        && let Resolved::Plain(v) = cmd.variable("NICO_DPF_DPU_CLUSTER_VIP", setup)
    {
        match v.parse::<IpAddr>() {
            Ok(ip) => {
                let vips = ctx.sd.network.service_vips.all();
                if let Some((key, _)) = vips.iter().find(|(_, s)| *s == ip) {
                    dpf_vip.push(format!(
                        "NICO_DPF_DPU_CLUSTER_VIP {ip} is also network.serviceVips.{key}; the DPU cluster VIP Service needs an address of its own"
                    ));
                }
                if ip == ctx.sd.network.kubernetes.api_vip {
                    dpf_vip.push(format!(
                        "NICO_DPF_DPU_CLUSTER_VIP {ip} is also network.kubernetes.apiVip; the DPU cluster VIP Service needs an address of its own"
                    ));
                }
            }
            Err(_) => dpf_vip.push(format!(
                "NICO_DPF_DPU_CLUSTER_VIP `{v}` is not an IP address"
            )),
        }
    }

    if cmd.unexpanded.is_empty() {
        problems.extend(dpf_vip);
    } else {
        let unreadable = cmd.unexpanded.join(" ");
        warnings.extend(
            dpf_vip
                .into_iter()
                .map(|p| format!("{p}; `{unreadable}` cannot be read here and may skip DPF")),
        );
    }

    // Tags are compared only for what the command installs: a stale value for a skipped
    // component is not a problem of this run.
    let tags: [(&str, Option<&str>, bool); 4] = [
        (
            "NICO_CORE_IMAGE_TAG",
            Some(v.infra_controller.as_str()),
            cmd.installs_core(),
        ),
        (
            "NICO_REST_IMAGE_TAG",
            Some(v.nico_rest.as_str()),
            cmd.installs_rest(),
        ),
        (
            "NICO_RMS_IMAGE_TAG",
            v.nv_rms.as_deref(),
            cmd.installs_rms(),
        ),
        (
            "NICO_DPF_IMAGE_TAG",
            v.doca_platform.as_deref(),
            cmd.installs_dpf(),
        ),
    ];
    let mut compared = 0;
    for (name, want, installs) in tags {
        if !installs {
            continue;
        }
        if let (Some(got), Some(want)) = (plain(name), want) {
            compared += 1;
            if got != want {
                // A word this tool cannot read may skip the component the tag is for.
                if cmd.unexpanded.is_empty() {
                    problems.push(format!("{name} {got}, versions says {want}"));
                } else {
                    warnings.push(format!(
                        "{name} {got}, versions says {want}; `{}` cannot be read here and may skip the component the tag is for",
                        cmd.unexpanded.join(" ")
                    ));
                }
            }
        }
    }

    let mut repos_matched = 0;
    // The TOML alone: a VIP annotation MetalLB would refuse is the VIP rows' finding, not a
    // reason to leave a missing variable unreported here; nor is a file that does not load,
    // which the Core rows report, so the comparison is skipped and the problems found stay.
    let core_toml = if cmd.installs_dpf() {
        match collaterals::core_toml(ctx) {
            Ok(loaded) => Some(loaded),
            Err(e) => {
                warnings.push(format!(
                    "the DPF repositories were not compared: the Core values do not load ({e:#})"
                ));
                None
            }
        }
    } else {
        None
    };
    if let Some((core_path, core_toml)) = core_toml {
        // A collateral not verified as the file setup.sh reads (`config.setup.command`
        // says why) cannot fail the repositories by itself.
        let core_values_unverified = values_flags(ctx, &cmd).core_values_unverified;
        // A variable named by source has a value this run cannot see: no URL can be held
        // against it, so the comparison is skipped for that run.
        let secret_repo = DPF_HELM_REPO_DEFAULTS.iter().any(|(var, _)| {
            matches!(
                cmd.variable(var, setup),
                Resolved::Secret | Resolved::Expression
            )
        });
        let named: Vec<String> = DPF_HELM_REPO_DEFAULTS
            .iter()
            .filter(|(var, _)| {
                !matches!(
                    cmd.variable(var, setup),
                    Resolved::Secret | Resolved::Expression
                )
            })
            .map(|(var, default)| plain(var).unwrap_or(default).to_string())
            .collect();
        if let Some(services) = core_toml
            .get("dpf")
            .and_then(|d| d.get("services"))
            .and_then(toml::Value::as_table)
        {
            for (service, _) in services {
                if let Some(url) = collaterals::toml_str(
                    &core_toml,
                    &format!("dpf.services.{service}.helm_repo_url"),
                ) {
                    if named.iter().any(|n| n == url) {
                        repos_matched += 1;
                    } else if secret_repo {
                        warnings.push(format!(
                            "[dpf.services.{service}] helm_repo_url {url} in {} equals none of the repository variables readable here; one comes from a source this check cannot read, so the match is not verified",
                            core_path.display()
                        ));
                    } else if core_values_unverified {
                        warnings.push(format!(
                            "[dpf.services.{service}] helm_repo_url {url} in {} is none of NICO_DPF_HELM_REPO_CARBIDE/_OCI/_HTTPS, and that file is not the one setup.sh reads, or not verified as it, so the mismatch is not certain",
                            core_path.display()
                        ));
                    } else if !cmd.unexpanded.is_empty() {
                        // A word this tool cannot read may skip DPF, and the repositories
                        // with it.
                        warnings.push(format!(
                            "[dpf.services.{service}] helm_repo_url {url} in {} is none of NICO_DPF_HELM_REPO_CARBIDE/_OCI/_HTTPS; `{}` cannot be read here and may skip DPF",
                            core_path.display(),
                            cmd.unexpanded.join(" ")
                        ));
                    } else {
                        problems.push(format!(
                            "[dpf.services.{service}] helm_repo_url {url} in {} is none of NICO_DPF_HELM_REPO_CARBIDE/_OCI/_HTTPS",
                            core_path.display()
                        ));
                    }
                }
            }
        }
    }

    // A variable setup.sh does not read is ignored at run time, so a misspelling of a
    // required one (`NICO_SKIP_DFP`) would pass every check above; it warns here.
    // A variable the command line itself expands (`--core-values "$CORE_VALUES"`) is read,
    // by the shell rather than setup.sh.
    // `$CORE` is not `$CORE_VALUES`: the name ends where a character that cannot continue
    // it begins.
    let referenced = |k: &str| {
        ["$", "${"].iter().any(|open| {
            setup
                .command
                .match_indices(&format!("{open}{k}"))
                .any(|(i, found)| {
                    !setup.command[i + found.len()..]
                        .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                })
        })
    };
    let unknown: Vec<&str> = setup
        .env
        .keys()
        .map(String::as_str)
        .filter(|k| !crate::setup_cmd::SETUP_SH_VARIABLES.contains(k) && !referenced(k))
        .collect();
    let observed = format!(
        "{} variables; {compared} tags compared with versions; {repos_matched} DPF repositories match",
        setup.env.len()
    );
    if !problems.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{observed}; {}", problems.join("; ")),
            fix: "set the variable in setup.env, or align versions and the TOML with it"
                .to_string(),
        });
    }
    if !unknown.is_empty() {
        warnings.push(format!(
            "not read by setup.sh: {} (misspelt, or meant for another tool)",
            unknown.join(", ")
        ));
    }
    if !warnings.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{observed}; {}", warnings.join("; ")),
            fix: "give a required variable a value, or a `{from: …}` source, in setup.env; check the spelling of one setup.sh does not read, or drop it".to_string(),
        });
    }
    Ok(Outcome::Pass(observed))
}

#[cfg(test)]
mod setup_tests {
    use super::*;
    use crate::fixture::observed;
    use crate::register::Register;

    const EXAMPLE: &str = include_str!("../../examples/site-def.yaml");
    const EXAMPLE_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/site-def.yaml");

    /// The example with each `(from, to)` spliced once, through `check`.
    fn outcome(splices: &[(&str, &str)], check: fn(&Ctx) -> eyre::Result<Outcome>) -> Outcome {
        let mut text = EXAMPLE.to_string();
        for (from, to) in splices {
            assert!(
                text.contains(from),
                "splice target `{from}` not in the example"
            );
            text = text.replacen(from, to, 1);
        }
        let sd = crate::sitedef::parse(&text).unwrap();
        let dec = crate::gate::effective_decisions(&sd, Register::builtin());
        let ctx = Ctx {
            sd: &sd,
            site_def_path: std::path::Path::new(EXAMPLE_PATH),
            decisions: &dec,
            evidence: None,
        };
        check(&ctx).unwrap()
    }

    const COMMAND: &str = "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms";

    #[test]
    fn setup_command_outcomes() {
        struct Case {
            name: &'static str,
            splices: &'static [(&'static str, &'static str)],
            want: fn(&Outcome) -> bool,
            observed_has: &'static str,
        }
        let cases = [
            Case {
                name: "the example's command agrees with its pinned decisions",
                splices: &[],
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "switches -y --skip-rms",
            },
            Case {
                name: "without --core-values and a relative setup.sh the collateral is unverified",
                splices: &[(
                    COMMAND,
                    "command: ./setup.sh -y --metallb-config values/metallb-config.yaml --skip-rms",
                )],
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "--core-values omitted: setup.sh reads its default values/nico-core.yaml relative to its own directory",
            },
            Case {
                name: "an external RMS in the components with --skip-rms passes",
                splices: &[(
                    "  optional-components: [REST group]",
                    "  optional-components: [REST group, RMS]\n  rms: External RMS",
                )],
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "switches -y --skip-rms",
            },
            Case {
                name: "a relative values path after a cd is reported as not verified",
                splices: &[(
                    COMMAND,
                    "command: cd ./elsewhere && ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                )],
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "values/nico-core.yaml is relative and the command changes directory",
            },
            Case {
                name: "RMS unticked without --skip-rms fails",
                splices: &[(
                    COMMAND,
                    "command: ./setup.sh -y --core-values values/nico-core.yaml",
                )],
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "RMS on by setup.command/env, rms says off",
            },
            Case {
                name: "--skip-vault while the credential store is Vault fails, as setup.sh's preflight would",
                splices: &[(
                    COMMAND,
                    "command: ./setup.sh -y --core-values values/nico-core.yaml --skip-rms --skip-vault",
                )],
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "Vault off by setup.command/env (--skip-vault) while the credential store is Vault KV",
            },
            Case {
                name: "--skip-vault with --skip-core deploys no Core, so its credential store is not held against it",
                splices: &[(
                    COMMAND,
                    "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms --skip-vault --skip-core",
                )],
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "switches -y --skip-rms --skip-vault --skip-core",
            },
            Case {
                name: "--skip-dpf against a pinned Install fails",
                splices: &[
                    (COMMAND, "command: ./setup.sh -y --skip-rms --skip-dpf"),
                    ("  # dpf: Install ", "  dpf: Install "),
                ],
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "DPF off by setup.command/env, dpf says on",
            },
            Case {
                name: "NICO_SKIP_DPF in the environment counts as skipping DPF",
                splices: &[
                    (
                        "    NICO_DPF_DPU_INTERFACE: ens1f0np0\n",
                        "    NICO_DPF_DPU_INTERFACE: ens1f0np0\n    NICO_SKIP_DPF: \"true\"\n",
                    ),
                    ("  # dpf: Install ", "  dpf: Install "),
                ],
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "DPF off by setup.command/env, dpf says on",
            },
            Case {
                name: "a values path given through a variable is the file the shell hands over",
                splices: &[
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values \"$CORE_VALUES\" --metallb-config values/metallb-config.yaml --skip-rms",
                    ),
                    (
                        "    REGISTRY_PULL_SECRET: { from: env }",
                        "    REGISTRY_PULL_SECRET: { from: env }\n    CORE_VALUES: values/nico-core.yaml",
                    ),
                ],
                want: |o| matches!(o, Outcome::Pass(_)),
                observed_has: "switches -y --skip-rms",
            },
            Case {
                name: "a values path the gate cannot read is said so, not called another file",
                splices: &[(
                    COMMAND,
                    "command: ./setup.sh -y --core-values $(pwd)/nico-core.yaml --skip-rms",
                )],
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "--core-values $(pwd)/nico-core.yaml cannot be read here",
            },
            Case {
                name: "a parent component is resolved before the paths are compared",
                splices: &[(
                    COMMAND,
                    "command: ./setup.sh -y --core-values helm-prereqs/values/../nico-core.yaml --skip-rms",
                )],
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "--core-values helm-prereqs/values/../nico-core.yaml names a file that is not present here",
            },
            Case {
                name: "a --core-values mismatch beside an unreadable word is unverified, not failed",
                splices: &[
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values values/other.yaml --metallb-config values/metallb-config.yaml --skip-rms $FLAGS",
                    ),
                    (
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    FLAGS: { from: env }",
                    ),
                ],
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "--core-values values/other.yaml is not the collateral ./helm-prereqs/values/nico-core.yaml, and the command has words not readable here ($FLAGS) that may name another file",
            },
            Case {
                name: "a component disagreement warns, not fails, while a word cannot be read",
                splices: &[
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms $FLAGS",
                    ),
                    (
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    FLAGS: { from: env }",
                    ),
                    (
                        "optional-components: [REST group]",
                        "optional-components: [Contour ingress]",
                    ),
                ],
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "`$FLAGS` cannot be read here and may carry the switch that changes it",
            },
            Case {
                name: "a bash -c string this tool cannot read is an unknown invocation, not another deployer",
                splices: &[
                    (COMMAND, "command: bash -c \"$DEPLOY\""),
                    (
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    DEPLOY: { from: env }",
                    ),
                ],
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "runs a `bash -c` string from a value this tool cannot read",
            },
            Case {
                name: "the Vault-free preflight warns, not fails, while a word may skip Core",
                splices: &[
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms --skip-vault $FLAGS",
                    ),
                    (
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    FLAGS: { from: env }",
                    ),
                ],
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "cannot be read here and may skip Core or install Vault",
            },
            Case {
                name: "an rms pin the readable switches contradict warns while a word cannot be read",
                splices: &[
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms $FLAGS",
                    ),
                    (
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    FLAGS: { from: env }",
                    ),
                    (
                        "  build-host: Yes\n",
                        "  build-host: Yes\n  rms: In-cluster nv-rms\n",
                    ),
                ],
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "RMS off by setup.command/env, rms says on; `$FLAGS` cannot be read here",
            },
            Case {
                name: "a leading parent component names a directory the comparison does not know",
                splices: &[(
                    COMMAND,
                    "command: ./setup.sh -y --core-values ../values/nico-core.yaml --skip-rms",
                )],
                want: |o| matches!(o, Outcome::Warn { .. }),
                observed_has: "--core-values ../values/nico-core.yaml names a file that is not present here",
            },
            Case {
                name: "a missing collateral fails even when the operand cannot be read",
                splices: &[
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config \"$METALLB_FILE\" --skip-rms",
                    ),
                    (
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    METALLB_FILE: { from: env }",
                    ),
                    (
                        "  metallbConfig: ./helm-prereqs/values/metallb-config.yaml\n",
                        "",
                    ),
                ],
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "--metallb-config $METALLB_FILE given, collaterals names no such file",
            },
            Case {
                name: "a literal dollar sign in a quoted operand is a path, not an expression",
                splices: &[(
                    COMMAND,
                    "command: ./setup.sh -y --core-values 'values/site$blue.yaml' --skip-rms",
                )],
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "--core-values values/site$blue.yaml is not the collateral",
            },
            Case {
                name: "a command that does not run setup.sh is skipped, not compared",
                splices: &[(COMMAND, "command: python3 tools/deploy.py --site dc1")],
                want: |o| matches!(o, Outcome::Skip(_)),
                observed_has: "the command does not run setup.sh",
            },
            Case {
                name: "a values flag naming another file fails with both paths",
                splices: &[(
                    COMMAND,
                    "command: ./setup.sh -y --core-values other.yaml --skip-rms",
                )],
                want: |o| matches!(o, Outcome::Fail { .. }),
                observed_has: "--core-values other.yaml is not the collateral ./helm-prereqs/values/nico-core.yaml",
            },
        ];
        for c in cases {
            let o = outcome(c.splices, setup_command);
            assert!((c.want)(&o), "{}: got {o:?}", c.name);
            let obs = observed(&o);
            assert!(obs.contains(c.observed_has), "{}: observed `{obs}`", c.name);
        }
    }

    /// `--core-values` naming a file not present here leaves the collateral unverified as
    /// the file setup.sh reads: its `[dpf]` text is not scanned as setup.sh's, so a
    /// difference there is a warning, not a predicted stop.
    #[test]
    fn an_unverified_core_values_operand_is_not_scanned_for_dpf() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "site-def.yaml",
            COMMAND,
            "command: ./setup.sh -y --core-values /srv/elsewhere/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
        );
        ex.splice(
            "helm-prereqs/values/nico-core.yaml",
            "      [dpf]\n      enabled = true\n",
            "      [dpf]\n      enabled = false\n",
        );
        let o = ex.run(setup_command);
        assert!(
            matches!(&o, Outcome::Warn { observed, .. }
                if observed.contains("is not verified against the collateral")),
            "{o:?}"
        );
    }

    /// A relative operand of the collateral's name is the collateral only where setup.sh
    /// reads it, its own directory: a bare `nico-core.yaml` is another file, not known
    /// from here, so the row warns instead of scanning the collateral in its place.
    #[test]
    fn an_operand_of_the_collaterals_name_elsewhere_is_not_verified() {
        let o = outcome(
            &[(
                COMMAND,
                "command: ./setup.sh -y --core-values nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
            )],
            setup_command,
        );
        assert!(
            matches!(&o, Outcome::Warn { observed, .. }
                if observed.contains("--core-values nico-core.yaml names a file that is not present here")),
            "{o:?}"
        );
    }

    /// A script in another directory reads a relative operand from there: the standard
    /// collateral is not that file, so the operand is unverified rather than matched by name.
    #[test]
    fn a_script_in_another_directory_does_not_match_the_collateral_by_name() {
        let o = outcome(
            &[(
                COMMAND,
                "command: ./other/setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
            )],
            setup_command,
        );
        assert!(
            matches!(&o, Outcome::Warn { observed, .. }
                if observed.contains("--core-values values/nico-core.yaml names a file that is not present here")),
            "{o:?}"
        );
    }

    /// With `--core-values` omitted and setup.sh's default file not present here, the
    /// Vault-free prediction is a warning too.
    #[test]
    fn an_unverified_default_values_file_is_not_scanned_for_the_vault_free_preflight() {
        let o = outcome(
            &[(COMMAND, "command: ./setup.sh -y --skip-rms --skip-vault")],
            setup_command,
        );
        assert!(
            matches!(&o, Outcome::Warn { observed, .. }
                if observed.contains("Vault-free preflight reads the values file")),
            "{o:?}"
        );
    }

    /// The Vault-free preflight reads the values file the command names: when that file is
    /// not present here, the collateral's `[secrets]` predicts nothing, and the row warns.
    #[test]
    fn an_unverified_core_values_operand_is_not_scanned_for_the_vault_free_preflight() {
        let o = outcome(
            &[(
                COMMAND,
                "command: ./setup.sh -y --core-values /srv/elsewhere/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms --skip-vault",
            )],
            setup_command,
        );
        assert!(
            matches!(&o, Outcome::Warn { observed, .. }
                if observed.contains("Vault-free preflight reads the values file")),
            "{o:?}"
        );
    }

    /// With the script named by an absolute path, a relative operand is read from the
    /// script's directory whatever `cd` the line runs: identity decides, and the file it
    /// establishes keeps its `[dpf]` scan.
    #[test]
    fn an_absolute_script_path_anchors_a_relative_operand_despite_a_cd() {
        let ex = crate::fixture::Example::new();
        let script = ex.path("helm-prereqs/setup.sh");
        ex.splice(
            "site-def.yaml",
            COMMAND,
            &format!(
                "command: bash -c 'cd /tmp && {} -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms'",
                script.display()
            ),
        );
        ex.splice(
            "helm-prereqs/values/nico-core.yaml",
            "      [dpf]\n      enabled = true\n",
            "      [dpf]\n      enabled = false\n",
        );
        let o = ex.run(setup_command);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("reads the [dpf] table's enabled as false")),
            "{o:?}"
        );
    }

    /// A tag mismatch beside a word this tool cannot read is a warning, never a failure:
    /// the exact variant, so the two cannot stand in for each other.
    #[test]
    fn an_unreadable_switch_turns_a_tag_mismatch_into_a_warning() {
        let o = outcome(
            &[
                (
                    COMMAND,
                    "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms $FLAGS",
                ),
                (
                    "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                    "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    FLAGS: { from: env }",
                ),
                (
                    "    NICO_CORE_IMAGE_TAG: v2026.10.15",
                    "    NICO_CORE_IMAGE_TAG: v2026.10.14",
                ),
            ],
            setup_env,
        );
        assert!(matches!(&o, Outcome::Warn { .. }), "{o:?}");
        let o = outcome(
            &[(
                "    NICO_CORE_IMAGE_TAG: v2026.10.15",
                "    NICO_CORE_IMAGE_TAG: v2026.10.14",
            )],
            setup_env,
        );
        assert!(matches!(&o, Outcome::Fail { .. }), "{o:?}");
    }

    /// setup.sh's `[dpf]` scan stops Core only when the command installs DPF and Core: a
    /// word this tool cannot read may skip either, so a failed scan is then a warning.
    #[test]
    fn the_dpf_scan_warns_while_a_word_may_skip_dpf_or_core() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "site-def.yaml",
            COMMAND,
            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms $FLAGS",
        );
        ex.splice(
            "site-def.yaml",
            "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
            "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    FLAGS: { from: env }",
        );
        ex.splice(
            "helm-prereqs/values/nico-core.yaml",
            "      [dpf]\n      enabled = true\n",
            "      [dpf]\n      enabled = false\n",
        );
        let o = ex.run(setup_command);
        assert!(
            matches!(&o, Outcome::Warn { observed, .. }
                if observed.contains("cannot be read here and may skip DPF or Core")),
            "{o:?}"
        );
    }

    /// A `cd` inside the `bash -c` string moves where setup.sh reads a relative operand
    /// from, as one on the outer line does.
    #[test]
    fn a_cd_inside_the_inner_shell_leaves_a_relative_operand_unverified() {
        let o = outcome(
            &[(
                COMMAND,
                "command: bash -c 'cd /srv/other && ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms'",
            )],
            setup_command,
        );
        assert!(
            matches!(&o, Outcome::Warn { observed, .. }
                if observed.contains("the command changes directory")),
            "{o:?}"
        );
    }

    /// The DPU cluster VIP is a LoadBalancer Service of its own: an address a planned
    /// Service VIP holds fails naming both.
    #[test]
    fn the_dpf_cluster_vip_must_not_be_a_service_vip() {
        let o = outcome(
            &[(
                "NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                "NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.200",
            )],
            setup_env,
        );
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("NICO_DPF_DPU_CLUSTER_VIP 10.10.126.200 is also network.serviceVips.ntp[1]")),
            "{o:?}"
        );
    }

    /// A required variable assigned a shell expression is a warning, not a failure: the
    /// value may well be set at run time, which this check cannot see.
    #[test]
    fn an_expression_valued_required_variable_warns() {
        let o = outcome(
            &[
                ("    NICO_DPF_DPU_INTERFACE: ens1f0np0\n", ""),
                (
                    COMMAND,
                    "command: NICO_DPF_DPU_INTERFACE=\"${SITE_IFACE:-}\" ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                ),
            ],
            setup_env,
        );
        assert!(
            matches!(&o, Outcome::Warn { observed, .. }
                if observed.contains("NICO_DPF_DPU_INTERFACE is a shell expression on the command line")),
            "{o:?}"
        );
    }

    #[test]
    fn setup_env_outcomes() {
        struct Case {
            name: &'static str,
            splices: &'static [(&'static str, &'static str)],
            pass: bool,
            observed_has: &'static str,
        }
        let cases = [
            Case {
                name: "the example's variables cover what its command installs",
                splices: &[],
                pass: true,
                observed_has: "variables; 2 tags compared with versions; 1 DPF repositories match",
            },
            Case {
                name: "a command that does not run setup.sh is skipped",
                splices: &[(COMMAND, "command: python3 tools/deploy.py --site dc1")],
                pass: false,
                observed_has: "the command does not run setup.sh",
            },
            Case {
                name: "a variable setup.sh does not read warns naming it",
                splices: &[(
                    "    KUBECONFIG: ~/.kube/site1\n",
                    "    KUBECONFIG: ~/.kube/site1\n    NICO_SKIP_DFP: \"true\"\n",
                )],
                pass: false,
                observed_has: "not read by setup.sh: NICO_SKIP_DFP",
            },
            Case {
                name: "a variable that is a prefix of one the command expands is not read",
                splices: &[
                    (
                        "    KUBECONFIG: ~/.kube/site1\n",
                        "    KUBECONFIG: ~/.kube/site1\n    CORE: values\n",
                    ),
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values \"$CORE_VALUES\" --metallb-config values/metallb-config.yaml --skip-rms",
                    ),
                ],
                pass: false,
                observed_has: "not read by setup.sh: CORE",
            },
            Case {
                name: "a variable assigned on the command line counts as set",
                splices: &[
                    ("    NICO_DPF_DPU_INTERFACE: ens1f0np0\n", ""),
                    (
                        COMMAND,
                        "command: NICO_DPF_DPU_INTERFACE=ens1f0np0 ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                    ),
                ],
                pass: true,
                observed_has: "variables;",
            },
            Case {
                name: "a required variable assigned a shell expression warns that its presence is not verified",
                splices: &[
                    ("    NICO_DPF_DPU_INTERFACE: ens1f0np0\n", ""),
                    (
                        COMMAND,
                        "command: NICO_DPF_DPU_INTERFACE=\"${SITE_IFACE:-}\" ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                    ),
                ],
                pass: false,
                observed_has: "NICO_DPF_DPU_INTERFACE is a shell expression on the command line, so whether it is set at run time is not verified here",
            },
            Case {
                name: "a Core tag differing from versions fails naming both",
                splices: &[(
                    "NICO_CORE_IMAGE_TAG: v2026.10.15",
                    "NICO_CORE_IMAGE_TAG: v2026.09.01",
                )],
                pass: false,
                observed_has: "NICO_CORE_IMAGE_TAG v2026.09.01, versions says v2026.10.15",
            },
            Case {
                name: "the DPU interface missing while DPF installs fails",
                splices: &[("    NICO_DPF_DPU_INTERFACE: ens1f0np0\n", "")],
                pass: false,
                observed_has: "NICO_DPF_DPU_INTERFACE not set",
            },
            Case {
                name: "a tag passed through from the environment on the command line is the tag",
                splices: &[(
                    COMMAND,
                    "command: NICO_CORE_IMAGE_TAG=\"${NICO_CORE_IMAGE_TAG}\" ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                )],
                pass: true,
                observed_has: "2 tags compared with versions",
            },
            Case {
                name: "an empty repository variable is setup.sh's default repository, so the Core values' URL no longer matches",
                splices: &[(
                    "NICO_DPF_HELM_REPO_CARBIDE: oci://registry.site1.dc1.example.net/nico-charts",
                    "NICO_DPF_HELM_REPO_CARBIDE: \"\"",
                )],
                pass: false,
                observed_has: "is none of NICO_DPF_HELM_REPO_CARBIDE/_OCI/_HTTPS",
            },
            Case {
                name: "an empty value is unset, as setup.sh reads it",
                splices: &[(
                    "NICO_DPF_DPU_INTERFACE: ens1f0np0",
                    "NICO_DPF_DPU_INTERFACE: \"\"",
                )],
                pass: false,
                observed_has: "NICO_DPF_DPU_INTERFACE not set",
            },
            Case {
                name: "an existing DPU cluster needs no Kamaji interface or VIP",
                splices: &[(
                    "    NICO_DPF_DPU_INTERFACE: ens1f0np0\n    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n",
                    "    NICO_DPF_EXISTING_CLUSTER_KUBECONFIG: ~/.kube/dpu-cluster\n",
                )],
                pass: true,
                observed_has: "variables; 2 tags compared with versions; 1 DPF repositories match",
            },
            Case {
                name: "a leftover VIP is not checked with an existing DPU cluster",
                splices: &[(
                    "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n",
                    "    NICO_DPF_DPU_CLUSTER_VIP: not-an-ip\n    NICO_DPF_EXISTING_CLUSTER_KUBECONFIG: ~/.kube/dpu-cluster\n",
                )],
                pass: true,
                observed_has: "variables;",
            },
            Case {
                name: "an existing DPU cluster kubeconfig given as a shell expression warns",
                splices: &[
                    (
                        "    NICO_DPF_DPU_INTERFACE: ens1f0np0\n    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n",
                        "",
                    ),
                    (
                        COMMAND,
                        "command: NICO_DPF_EXISTING_CLUSTER_KUBECONFIG=\"${DPU_KUBECONFIG:-}\" ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                    ),
                ],
                pass: false,
                observed_has: "NICO_DPF_EXISTING_CLUSTER_KUBECONFIG is a shell expression on the command line, so whether it is set at run time is not verified here",
            },
            Case {
                name: "an empty existing DPU cluster kubeconfig is Kamaji, as setup.sh reads it",
                splices: &[(
                    "    NICO_DPF_DPU_INTERFACE: ens1f0np0\n    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n",
                    "    NICO_DPF_EXISTING_CLUSTER_KUBECONFIG: \"\"\n",
                )],
                pass: false,
                observed_has: "NICO_DPF_DPU_INTERFACE not set",
            },
            Case {
                name: "the same variable missing with --skip-dpf passes",
                splices: &[
                    ("    NICO_DPF_DPU_INTERFACE: ens1f0np0\n", ""),
                    (COMMAND, "command: ./setup.sh -y --skip-rms --skip-dpf"),
                ],
                pass: true,
                observed_has: "0 DPF repositories match",
            },
            Case {
                name: "a DPF repository the variables do not name fails",
                splices: &[(
                    "NICO_DPF_HELM_REPO_CARBIDE: oci://registry.site1.dc1.example.net/nico-charts",
                    "NICO_DPF_HELM_REPO_CARBIDE: oci://registry.site1.dc1.example.net/other-charts",
                )],
                pass: false,
                observed_has: "[dpf.services.dpu_agent] helm_repo_url oci://registry.site1.dc1.example.net/nico-charts",
            },
            Case {
                name: "a repository mismatch warns, not fails, while a word may skip DPF",
                splices: &[
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms $FLAGS",
                    ),
                    (
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    FLAGS: { from: env }",
                    ),
                    (
                        "NICO_DPF_HELM_REPO_CARBIDE: oci://registry.site1.dc1.example.net/nico-charts",
                        "NICO_DPF_HELM_REPO_CARBIDE: oci://registry.site1.dc1.example.net/other-charts",
                    ),
                ],
                pass: false,
                observed_has: "is none of NICO_DPF_HELM_REPO_CARBIDE/_OCI/_HTTPS; `$FLAGS` cannot be read here and may skip DPF",
            },
            Case {
                name: "a repository mismatch against a Core file setup.sh is not known to read warns",
                splices: &[
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values /srv/elsewhere/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                    ),
                    (
                        "NICO_DPF_HELM_REPO_CARBIDE: oci://registry.site1.dc1.example.net/nico-charts",
                        "NICO_DPF_HELM_REPO_CARBIDE: oci://registry.site1.dc1.example.net/other-charts",
                    ),
                ],
                pass: false,
                observed_has: "or not verified as it, so the mismatch is not certain",
            },
            Case {
                name: "a tag mismatch warns, not fails, while a word may skip its component",
                splices: &[
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms $FLAGS",
                    ),
                    (
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    FLAGS: { from: env }",
                    ),
                    (
                        "    NICO_CORE_IMAGE_TAG: v2026.10.15",
                        "    NICO_CORE_IMAGE_TAG: v2026.10.14",
                    ),
                ],
                pass: false,
                observed_has: "NICO_CORE_IMAGE_TAG v2026.10.14, versions says v2026.10.15; `$FLAGS` cannot be read here and may skip the component the tag is for",
            },
            Case {
                name: "a missing variable warns, not fails, while a word may skip its component",
                splices: &[
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms $FLAGS",
                    ),
                    (
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                        "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    FLAGS: { from: env }",
                    ),
                    ("    NICO_CORE_IMAGE_TAG: v2026.10.15\n", ""),
                ],
                pass: false,
                observed_has: "NICO_CORE_IMAGE_TAG not set; `$FLAGS` cannot be read here and may skip the component the variable serves",
            },
            Case {
                name: "a repository mismatch against a Core file named by an unreadable operand warns",
                splices: &[
                    (
                        COMMAND,
                        "command: ./setup.sh -y --core-values $(pwd)/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                    ),
                    (
                        "NICO_DPF_HELM_REPO_CARBIDE: oci://registry.site1.dc1.example.net/nico-charts",
                        "NICO_DPF_HELM_REPO_CARBIDE: oci://registry.site1.dc1.example.net/other-charts",
                    ),
                ],
                pass: false,
                observed_has: "or not verified as it, so the mismatch is not certain",
            },
            Case {
                name: "a repository variable from a secret source is not compared, so the URL only it could name warns",
                splices: &[(
                    "NICO_DPF_HELM_REPO_CARBIDE: oci://registry.site1.dc1.example.net/nico-charts",
                    "NICO_DPF_HELM_REPO_CARBIDE: { from: env }",
                )],
                pass: false,
                observed_has: "equals none of the repository variables readable here",
            },
        ];
        for c in cases {
            let o = outcome(c.splices, setup_env);
            assert_eq!(
                matches!(o, Outcome::Pass(_)),
                c.pass,
                "{}: got {o:?}",
                c.name
            );
            let obs = observed(&o);
            assert!(obs.contains(c.observed_has), "{}: observed `{obs}`", c.name);
        }
    }
    /// An absolute operand names one file: the collateral itself passes; a copy of it
    /// elsewhere under the same name does not.
    #[test]
    fn an_absolute_values_path_is_compared_by_identity() {
        let ex = crate::fixture::Example::new();
        let real = ex.path("helm-prereqs/values/nico-core.yaml");
        ex.splice(
            "site-def.yaml",
            COMMAND,
            &format!(
                "command: ./setup.sh -y --core-values {} --metallb-config values/metallb-config.yaml --skip-rms",
                real.display()
            ),
        );
        let o = ex.run(setup_command);
        assert!(matches!(o, Outcome::Pass(_)), "{o:?}");
        let elsewhere = ex.path("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("the copy is writable");
        std::fs::copy(&real, elsewhere.join("nico-core.yaml")).expect("the copy is writable");
        ex.splice(
            "site-def.yaml",
            &real.display().to_string(),
            &elsewhere.join("nico-core.yaml").display().to_string(),
        );
        let o = ex.run(setup_command);
        assert!(
            matches!(o, Outcome::Fail { .. })
                && crate::fixture::observed(&o).contains("is not the collateral"),
            "{o:?}"
        );
    }

    /// DPF skipped while the TOML writes deployments warns, naming each: setup.sh leaves
    /// them undeployed. An empty deployments table has none to name and warns of nothing.
    #[test]
    fn dpf_skipped_against_written_deployments_warns() {
        for (tables, named) in [
            (
                "      [dpf.deployments.bf4_generic]\n      bluefield_software = \"x\"\n\n",
                Some("which stay undeployed: bf4_generic"),
            ),
            (
                "      [dpf.deployments.bf3]\n      bfb_url = \"http://x/bf3.bfb\"\n\n      [dpf.deployments.bf4_generic]\n      bluefield_software = \"x\"\n\n",
                Some("which stay undeployed: bf3, bf4_generic"),
            ),
            ("      [dpf.deployments]\n\n", None),
        ] {
            let ex = crate::fixture::Example::new();
            ex.splice("site-def.yaml", COMMAND, &format!("{COMMAND} --skip-dpf"));
            ex.splice(
                "helm-prereqs/values/nico-core.yaml",
                "      [secrets]\n",
                &format!("{tables}      [secrets]\n"),
            );
            let o = ex.run(setup_command);
            let observed = crate::fixture::observed(&o);
            match named {
                Some(text) => assert!(
                    matches!(o, Outcome::Warn { .. }) && observed.contains(text),
                    "{tables}: {o:?}"
                ),
                None => assert!(!observed.contains("undeployed"), "{tables}: {o:?}"),
            }
        }
    }
}

/// The `n`th address of a prefix, counting the network address as 0.
fn nth_address(p: &IpNet, n: u32) -> IpAddr {
    match p {
        IpNet::V4(p) => IpAddr::V4((u32::from(p.network()).wrapping_add(n)).into()),
        IpNet::V6(p) => IpAddr::V6((u128::from(p.network()).wrapping_add(u128::from(n))).into()),
    }
}

/// A BGPPeer the site definition says MetalLB must have.
struct ExpectedPeer {
    host: String,
    peer_asn: u32,
    peer_address: IpAddr,
}

/// The MetalLB site configuration against the VIPs the Core values pin and the peers
/// the ASN layout and the control-plane prefix determine.
fn metallb_rules(ctx: &Ctx) -> eyre::Result<Outcome> {
    let Some(m) = collaterals::metallb_config(ctx)? else {
        return Ok(Outcome::Skip(
            "no collaterals.metallbConfig: another tool renders MetalLB".to_string(),
        ));
    };
    let core = collaterals::core_values(ctx)?;
    let n = &ctx.sd.network;

    let mut vips: Vec<(String, IpAddr)> = core.vips;
    // The site definition's VIPs join the values' own; one the values already carry is
    // not listed twice (the agreement check reports a disagreement between the two).
    for (k, ip) in n.service_vips.all() {
        if !vips.iter().any(|(_, v)| *v == ip) {
            vips.push((format!("serviceVips.{k}"), ip));
        }
    }
    // setup.sh renders `dpu-cluster-vip-service` when `NICO_DPF_METALLB_POOL` names a pool:
    // a LoadBalancer Service pinning `NICO_DPF_DPU_CLUSTER_VIP` as its `loadBalancerIP`,
    // which MetalLB serves from a pool holding it like the others. Its `metallb.io/
    // address-pool` annotation is a spelling MetalLB 0.14.5 does not read, so the pool
    // named constrains nothing; one the configuration does not define is still a mistake.
    let cmd = SetupCommand::parse(&ctx.sd.setup);
    let mut dpf_pool_problem: Option<String> = None;
    if cmd.runs_setup_sh()
        && cmd.installs_dpf_on_kamaji(&ctx.sd.setup)
        && let Resolved::Plain(pool) = cmd.variable("NICO_DPF_METALLB_POOL", &ctx.sd.setup)
        && !pool.trim().is_empty()
    {
        if let Resolved::Plain(v) = cmd.variable("NICO_DPF_DPU_CLUSTER_VIP", &ctx.sd.setup)
            && let Ok(ip) = v.parse::<IpAddr>()
        {
            vips.push(("NICO_DPF_DPU_CLUSTER_VIP".to_string(), ip));
        }
        if !m.pools.iter().any(|p| p.name == pool.trim()) {
            dpf_pool_problem = Some(format!(
                "NICO_DPF_METALLB_POOL names IPAddressPool {}, which the MetalLB configuration does not define",
                pool.trim()
            ));
        }
    }
    // A Service naming its pool (`metallb.universe.tf/address-pool`) is served from that
    // pool alone: MetalLB refuses the request when the pinned address lies elsewhere.
    let requests = core.vip_pools;
    // A pool with `serviceAllocation` serves the namespaces and Services it selects alone,
    // which this check does not evaluate: a VIP only such a pool holds is not confirmed.
    let mut restricted: Vec<String> = Vec::new();
    let mut restricted_by = |k: &str, ip: &IpAddr, pool: &str| {
        restricted.push(format!(
            "{k} {ip} is in IPAddressPool {pool}, whose serviceAllocation restricts it to namespaces this check does not evaluate"
        ));
    };
    let mut problems: Vec<String> = vips
        .iter()
        .filter_map(|(k, ip)| {
            if let Some((_, pool)) = requests.iter().find(|(path, _)| path == k) {
                return Some(match m.pools.iter().find(|p| p.name == *pool) {
                    Some(p) if p.hands_out(*ip) => {
                        if p.service_allocation {
                            restricted_by(k, ip, &p.name);
                        }
                        return None;
                    }
                    Some(_) => format!(
                        "{k} {ip} requests IPAddressPool {pool}, which does not hand it out (MetalLB refuses the request)"
                    ),
                    None => format!(
                        "{k} requests IPAddressPool {pool}, which the MetalLB configuration does not define"
                    ),
                });
            }
            let serving: Vec<&collaterals::Pool> =
                m.pools.iter().filter(|p| p.hands_out(*ip)).collect();
            if serving.iter().any(|p| !p.service_allocation) {
                return None;
            }
            if let Some(p) = serving.first() {
                restricted_by(k, ip, &p.name);
                return None;
            }
            // Inside a pool's span but withheld: MetalLB 0.14.5 refuses a requested IPv4
            // ending in .0 or .255 when the pool sets `avoidBuggyIPs`.
            Some(match m.pools.iter().find(|p| p.contains(*ip)) {
                Some(p) => format!(
                    "{k} {ip} ends in .0 or .255, which IPAddressPool {} withholds (avoidBuggyIPs)",
                    p.name
                ),
                None => format!("{k} {ip} outside every pool"),
            })
        })
        .collect();
    // An annotation MetalLB would refuse or not read pins nothing: the Service takes any
    // address, so the planned VIP is not what it serves.
    problems.extend(
        core.vip_errors
            .iter()
            .map(|e| format!("loadBalancerIPs MetalLB would refuse or not read: {e}")),
    );
    // A pin the cluster's stack decides is compared as written and reported, not confirmed.
    let vip_notes: Vec<String> = core
        .vip_notes
        .iter()
        .map(|e| format!("loadBalancerIPs not verified as assignable: {e}"))
        .collect();
    problems.extend(dpf_pool_problem);
    // MetalLB 0.14.5 allocates all of a Service's addresses from one pool: a dual-stack
    // pin whose addresses lie in two pools is refused.
    let mut by_service: Vec<(&str, Vec<IpAddr>)> = Vec::new();
    for (k, ip) in &vips {
        match by_service.iter_mut().find(|(s, _)| *s == k.as_str()) {
            Some((_, list)) => list.push(*ip),
            None => by_service.push((k.as_str(), vec![*ip])),
        }
    }
    for (k, ips) in by_service.iter().filter(|(_, ips)| ips.len() > 1) {
        if !m
            .pools
            .iter()
            .any(|p| ips.iter().all(|ip| p.hands_out(*ip)))
        {
            problems.push(format!(
                "{k} pins {}; no one IPAddressPool hands out all of them, and MetalLB 0.14.5 allocates a Service's addresses from one pool",
                ips.iter().map(ToString::to_string).collect::<Vec<_>>().join(" and ")
            ));
        }
    }
    // MetalLB refuses a configuration whose entries intersect, within or across pools;
    // adjacent entries are fine.
    let entries: Vec<(&str, &collaterals::Addresses)> = m
        .pools
        .iter()
        .flat_map(|p| p.addresses.iter().map(move |a| (p.name.as_str(), a)))
        .collect();
    for (i, (pa, a)) in entries.iter().enumerate() {
        for (pb, b) in &entries[i + 1..] {
            if a.intersects(b) {
                problems.push(format!(
                    "IPAddressPool {pa} {a} overlaps IPAddressPool {pb} {b}"
                ));
            }
        }
    }

    // Notes that hold in either mode, read before the modes part.
    // With every pool `autoAssign: false`, a Service pinning nothing gets no VIP.
    if !m.pools.is_empty() && m.pools.iter().all(|p| !p.auto_assign) {
        restricted.push(
            "every IPAddressPool has autoAssign: false, so a LoadBalancer Service with no loadBalancerIPs pin and no address-pool request gets no VIP"
                .to_string(),
        );
    }
    restricted.extend(vip_notes);

    // One announcement mode: MetalLB is set up here over BGP or in L2, not both, and
    // setup.sh's preflight refuses a manifest carrying both.
    if !m.peers.is_empty() && !m.l2_advertisements.is_empty() {
        problems.push(format!(
            "{} has both BGPPeers and an L2Advertisement; MetalLB is set up in one mode, BGP or L2",
            m.path.display()
        ));
    }
    if m.peers.is_empty() && !m.l2_advertisements.is_empty() {
        let observed = format!(
            "L2 mode: {} VIPs in {} pools, no BGPPeer in {}",
            vips.len(),
            m.pools.len(),
            m.path.display()
        );
        // As over BGP: a pool that holds a VIP is announced only when an advertisement
        // covers it; one that selects pools by label is not evaluated here.
        let mut unevaluated: Vec<String> = Vec::new();
        for pool in &m.pools {
            if !vips.iter().any(|(_, ip)| pool.contains(*ip)) {
                continue;
            }
            let coverage: Vec<collaterals::Coverage> =
                m.l2_advertisements.iter().map(|a| a.covers(pool)).collect();
            if coverage.contains(&collaterals::Coverage::Named) {
                continue;
            }
            if coverage.contains(&collaterals::Coverage::Unknown) {
                unevaluated.push(pool.name.clone());
                continue;
            }
            let names: Vec<&str> = m
                .l2_advertisements
                .iter()
                .map(|a| a.name.as_str())
                .collect();
            problems.push(format!(
                "IPAddressPool {} holds service VIPs but no L2Advertisement covers it (advertisements: {})",
                pool.name,
                names.join(", ")
            ));
        }
        let observed = if unevaluated.is_empty() {
            observed
        } else {
            format!(
                "{observed}; coverage by selector not evaluated for {}",
                unevaluated.join(", ")
            )
        };
        let observed = if restricted.is_empty() {
            observed
        } else {
            format!("{observed}; {}", restricted.join("; "))
        };
        if !problems.is_empty() {
            return Ok(Outcome::Fail {
                observed: format!("{observed}; {}", problems.join("; ")),
                fix: "edit the pool so every VIP lies inside one".to_string(),
            });
        }
        return Ok(Outcome::Warn {
            observed,
            fix: "L2 advertisement is for development and test; production sites peer over BGP"
                .to_string(),
        });
    }
    for p in &m.peers {
        if !p.unsupported_selectors.is_empty() {
            problems.push(format!(
                "BGPPeer {} uses node selectors this check does not evaluate ({}); select by kubernetes.io/hostname In",
                p.name,
                p.unsupported_selectors.join(", ")
            ));
        }
    }

    let no_dpu = ctx.decided("dpu-in-the-site-controllers", "no DPU");
    let my_asn = n.site_controller_routes_asn();
    // With no DPU the sessions come from `torPeers`, which is optional: with none stated the
    // layout expects nothing, and the peers are left uncompared rather than all unexpected.
    let sessions_stated = !no_dpu
        || ctx
            .sd
            .hosts
            .site_controllers
            .iter()
            .any(|c| c.tor_peers.as_ref().is_some_and(|t| !t.is_empty()));
    if !sessions_stated {
        restricted.push(format!(
            "no site controller states torPeers, so the {} BGPPeers are not compared with the layout",
            m.peers.len()
        ));
    }
    let mut expected: Vec<ExpectedPeer> = Vec::new();
    for c in ctx
        .sd
        .hosts
        .site_controllers
        .iter()
        .filter(|_| sessions_stated)
    {
        if no_dpu {
            for t in c.tor_peers.iter().flatten() {
                expected.push(ExpectedPeer {
                    host: c.host_name.clone(),
                    peer_asn: t.asn,
                    peer_address: t.address,
                });
            }
        } else {
            expected.push(ExpectedPeer {
                host: c.host_name.clone(),
                peer_asn: n.site_controller_asn(c.node_id),
                peer_address: nth_address(
                    &n.forge_control_plane_prefix,
                    c.node_id.saturating_sub(1) * 2,
                ),
            });
        }
    }
    let mut matched = 0;
    let mut used: Vec<&str> = Vec::new();
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for e in &expected {
        // By hostname selector first; by address only for a peer whose selector does not
        // exclude this controller (no selector, or one that names it).
        // By hostname selector first: the peer at the expected address among those
        // selecting the controller, else (in the DPU layout) any selecting it; by address
        // only for a peer whose selector does not exclude this controller.
        let selects = |p: &&collaterals::Peer| p.hostnames.contains(&e.host);
        let found = m
            .peers
            .iter()
            .find(|p| selects(p) && p.peer_address == e.peer_address)
            .or_else(|| (!no_dpu).then(|| m.peers.iter().find(selects)).flatten())
            .or_else(|| {
                m.peers.iter().find(|p| {
                    p.peer_address == e.peer_address
                        && (p.hostnames.is_empty() || p.hostnames.contains(&e.host))
                })
            });
        let Some(p) = found else {
            problems.push(format!("no BGPPeer for {} ({})", e.host, e.peer_address));
            continue;
        };
        used.push(p.name.as_str());
        pairs.push((e.host.as_str(), p.name.as_str()));
        let mut wrong = Vec::new();
        if p.my_asn != my_asn {
            wrong.push(format!("myASN {}, layout says {my_asn}", p.my_asn));
        }
        if p.peer_asn != e.peer_asn {
            wrong.push(format!(
                "peerASN {}, layout says {}",
                p.peer_asn, e.peer_asn
            ));
        }
        if p.peer_address != e.peer_address {
            wrong.push(format!(
                "peerAddress {}, layout says {}",
                p.peer_address, e.peer_address
            ));
        }
        if wrong.is_empty() {
            matched += 1;
        } else {
            problems.push(format!("{} ({}): {}", e.host, p.name, wrong.join(", ")));
        }
    }

    // A peer the layout does not expect opens a session no controller answers, or shadows
    // one that does: every configured peer must be one of the expected sessions.
    for p in m
        .peers
        .iter()
        .filter(|p| sessions_stated && !used.contains(&p.name.as_str()))
    {
        problems.push(format!(
            "BGPPeer {} (peerAddress {}, peerASN {}) matches no site controller session the layout expects",
            p.name, p.peer_address, p.peer_asn
        ));
    }

    // A peer runs from every controller its selector names: each must be a session the
    // layout expects of that peer (the plain-NIC layout may expect one ToR peer of several
    // controllers; the DPU layout expects each controller's own).
    for p in m.peers.iter().filter(|_| sessions_stated) {
        // MetalLB runs a peer with no nodeSelectors from every speaker: from every controller.
        let runs_from: Vec<&str> = if p.hostnames.is_empty() {
            ctx.sd
                .hosts
                .site_controllers
                .iter()
                .map(|c| c.host_name.as_str())
                .collect()
        } else {
            p.hostnames.iter().map(String::as_str).collect()
        };
        for h in runs_from
            .into_iter()
            .filter(|h| !pairs.contains(&(*h, p.name.as_str())))
        {
            problems.push(format!(
                "BGPPeer {} {} {h}, for which the layout expects no session with peerAddress {} and peerASN {}",
                p.name,
                if p.hostnames.is_empty() {
                    "has no nodeSelectors and so runs from"
                } else {
                    "also selects"
                },
                p.peer_address,
                p.peer_asn
            ));
        }
    }

    // Over BGP, a pool announces only through a BGPAdvertisement that covers it. An
    // advertisement that selects pools by label is not evaluated here; its coverage is
    // reported as unknown rather than guessed either way.
    let mut unevaluated: Vec<String> = Vec::new();
    if m.peers.is_empty() {
        // Neither a BGPPeer nor an L2Advertisement (that case returned above): nothing
        // announces the pools, so a VIP in one is unreachable.
        for pool in &m.pools {
            if vips.iter().any(|(_, ip)| pool.contains(*ip)) {
                problems.push(format!(
                    "IPAddressPool {} holds service VIPs and nothing announces it: no BGPPeer, no L2Advertisement",
                    pool.name
                ));
            }
        }
    } else {
        for pool in &m.pools {
            if !vips.iter().any(|(_, ip)| pool.contains(*ip)) {
                continue;
            }
            let coverage: Vec<collaterals::Coverage> =
                m.advertisements.iter().map(|a| a.covers(pool)).collect();
            if coverage.contains(&collaterals::Coverage::Named) {
                continue;
            }
            if coverage.contains(&collaterals::Coverage::Unknown) {
                unevaluated.push(pool.name.clone());
                continue;
            }
            let names: Vec<&str> = m.advertisements.iter().map(|a| a.name.as_str()).collect();
            problems.push(format!(
                "IPAddressPool {} holds service VIPs but no BGPAdvertisement covers it (advertisements: {})",
                pool.name,
                if names.is_empty() { "none".to_string() } else { names.join(", ") }
            ));
        }
    }
    let pool_names: Vec<&str> = m.pools.iter().map(|p| p.name.as_str()).collect();
    let mut observed = format!(
        "{} VIPs in {} pools ({}); {}",
        vips.len(),
        m.pools.len(),
        pool_names.join(", "),
        if sessions_stated {
            format!("{matched} of {} peers match", expected.len())
        } else {
            format!("{} peers not compared", m.peers.len())
        }
    );
    if !unevaluated.is_empty() {
        observed.push_str(&format!(
            "; BGPAdvertisement coverage of {} by selectors not evaluated",
            unevaluated.join(", ")
        ));
    }
    if !problems.is_empty() {
        Ok(Outcome::Fail {
            observed: format!("{observed}; {}", problems.join("; ")),
            fix: format!(
                "edit the pool or the peer in {}, or the value in site-def.yaml it disagrees with",
                m.path.display()
            ),
        })
    } else if !restricted.is_empty() || !unevaluated.is_empty() {
        Ok(Outcome::Warn {
            observed: if restricted.is_empty() {
                observed
            } else {
                format!("{observed}; {}", restricted.join("; "))
            },
            fix: "confirm by hand what this check could not evaluate: a pool's serviceAllocation, or the nodes and peers an advertisement selects".to_string(),
        })
    } else {
        Ok(Outcome::Pass(observed))
    }
}

#[cfg(test)]
mod metallb_tests {
    use super::*;
    use crate::fixture::{Example, observed};

    const METALLB: &str = "helm-prereqs/values/metallb-config.yaml";

    /// MetalLB 0.14.5 withholds .0 and .255 from a pool that sets `avoidBuggyIPs`, so a VIP
    /// pinned to one is never allocated, in the pool's span or not.
    #[test]
    fn a_vip_withheld_by_avoid_buggy_ips_fails() {
        let ex = Example::new();
        ex.splice(
            METALLB,
            "  addresses:\n    - 10.10.126.194-10.10.126.207\n",
            "  avoidBuggyIPs: true\n  addresses:\n    - 10.10.126.194-10.10.126.207\n    - 10.10.126.255/32\n",
        );
        ex.splice(
            "helm-prereqs/values/nico-core.yaml",
            "metallb.universe.tf/loadBalancerIPs: 10.10.126.194\n",
            "metallb.universe.tf/loadBalancerIPs: 10.10.126.255\n",
        );
        let o = ex.run(metallb_rules);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("10.10.126.255 ends in .0 or .255, which IPAddressPool vip-pool-internal withholds (avoidBuggyIPs)")),
            "{o:?}"
        );
    }

    /// A Service naming its pool is served from that pool alone; a VIP pinned elsewhere is
    /// a request MetalLB refuses, however well the address fits another pool.
    /// In a kustomize directory a resource marked `config.kubernetes.io/local-config` is not
    /// rendered: a pool so marked holds no VIP for MetalLB.
    #[test]
    fn a_local_config_pool_in_a_kustomize_directory_is_not_read() {
        let ex = crate::fixture::Example::new();
        let dir = ex.path("helm-prereqs/values/metallb");
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = std::fs::read_to_string(ex.path(METALLB)).unwrap();
        // The external pool only as a local-config resource: the nico-api VIP then has no
        // rendered pool.
        let manifest = manifest.replace(
            "kind: IPAddressPool\nmetadata:\n  name: vip-pool-external\n",
            "kind: IPAddressPool\nmetadata:\n  name: vip-pool-external\n  annotations:\n    config.kubernetes.io/local-config: \"true\"\n",
        );
        assert!(manifest.contains("local-config"));
        std::fs::write(dir.join("metallb.yaml"), manifest).unwrap();
        std::fs::write(
            dir.join("kustomization.yaml"),
            "resources:\n  - metallb.yaml\n",
        )
        .unwrap();
        ex.splice(
            "site-def.yaml",
            "metallbConfig: ./helm-prereqs/values/metallb-config.yaml",
            "metallbConfig: ./helm-prereqs/values/metallb",
        );
        ex.splice(
            "site-def.yaml",
            "--metallb-config values/metallb-config.yaml",
            "--metallb-config values/metallb",
        );
        let o = ex.run(metallb_rules);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. } if observed.contains("vip-pool-external") || observed.contains("10.10.126.208")),
            "{o:?}"
        );
    }

    /// A directory with two kustomization files is refused as kustomize refuses it.
    #[test]
    fn a_directory_with_two_kustomization_files_is_refused() {
        let ex = crate::fixture::Example::new();
        let dir = ex.path("helm-prereqs/values/metallb");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(ex.path(METALLB), dir.join("metallb.yaml")).unwrap();
        for name in ["kustomization.yaml", "kustomization.yml"] {
            std::fs::write(dir.join(name), "resources:\n  - metallb.yaml\n").unwrap();
        }
        ex.splice(
            "site-def.yaml",
            "metallbConfig: ./helm-prereqs/values/metallb-config.yaml",
            "metallbConfig: ./helm-prereqs/values/metallb",
        );
        ex.splice(
            "site-def.yaml",
            "--metallb-config values/metallb-config.yaml",
            "--metallb-config values/metallb",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}").contains("more than one kustomization file"),
            "{e:#}"
        );
    }

    /// A pool inside a `kind: List` inside another is read as `kubectl apply` reads it.
    #[test]
    fn a_pool_in_a_nested_list_is_read() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "apiVersion: metallb.io/v1beta1\nkind: IPAddressPool\nmetadata:\n  name: vip-pool-internal\n  namespace: metallb-system\nspec:\n  addresses:\n    - 10.10.126.194-10.10.126.207\n",
            "apiVersion: v1\nkind: List\nitems:\n  - apiVersion: v1\n    kind: List\n    items:\n      - apiVersion: metallb.io/v1beta1\n        kind: IPAddressPool\n        metadata:\n          name: vip-pool-internal\n          namespace: metallb-system\n        spec:\n          addresses:\n            - 10.10.126.194-10.10.126.207\n",
        );
        let o = ex.run(metallb_rules);
        assert!(!matches!(o, Outcome::Fail { .. }), "{o:?}");
    }

    /// A kustomization relabelling its resources decides what the pool selectors reach:
    /// it has to be rendered first.
    #[test]
    fn a_kustomization_with_label_transforms_needs_rendering() {
        let ex = crate::fixture::Example::new();
        let dir = ex.path("helm-prereqs/values/metallb");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(ex.path(METALLB), dir.join("metallb.yaml")).unwrap();
        std::fs::write(
            dir.join("kustomization.yaml"),
            "commonLabels:\n  site: east\nresources:\n  - metallb.yaml\n",
        )
        .unwrap();
        ex.splice(
            "site-def.yaml",
            "metallbConfig: ./helm-prereqs/values/metallb-config.yaml",
            "metallbConfig: ./helm-prereqs/values/metallb",
        );
        ex.splice(
            "site-def.yaml",
            "--metallb-config values/metallb-config.yaml",
            "--metallb-config values/metallb",
        );
        let e = ex.try_run(metallb_rules).expect_err("rendered first");
        assert!(
            format!("{e:#}").contains("`commonLabels` relabels every resource"),
            "{e:#}"
        );
    }

    /// MetalLB refuses a BGPAdvertisement whose aggregation length is shorter than a
    /// selected pool's prefix: the loader refuses it too, so it never counts as coverage.
    #[test]
    fn a_short_aggregation_length_is_refused() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "  ipAddressPools:\n    - vip-pool-internal\n",
            "  aggregationLength: 24\n  ipAddressPools:\n    - vip-pool-internal\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        // The internal pool is a range summarised as /31 + /30 + /29: its widest CIDR counts.
        assert!(
            format!("{e:#}").contains("aggregationLength 24 is shorter than IPAddressPool vip-pool-internal 10.10.126.194-10.10.126.207 (its widest CIDR is a /29)"),
            "{e:#}"
        );
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "  ipAddressPools:\n    - vip-pool-internal\n",
            "  aggregationLength: 33\n  ipAddressPools:\n    - vip-pool-internal\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}").contains("aggregationLength is not a prefix length (0 to 32)"),
            "{e:#}"
        );
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "  ipAddressPools:\n    - vip-pool-internal\n",
            "  aggregationLength: 29\n  ipAddressPools:\n    - vip-pool-internal\n",
        );
        assert!(matches!(ex.run(metallb_rules), Outcome::Pass(_)));
    }

    /// An advertisement list field of another shape is refused, as the CRD refuses it, not
    /// read as "every pool".
    #[test]
    fn a_non_list_advertisement_field_is_refused() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "  ipAddressPools:\n",
            "  ipAddressPoolSelectors: { matchLabels: { role: vip } }\n  ipAddressPools:\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}").contains("ipAddressPoolSelectors is not a list"),
            "{e:#}"
        );
    }

    /// A per-pod VIP pinned in a family the Service does not render is refused where the
    /// annotations are read, so the Helm and MetalLB rows report it.
    #[test]
    fn a_per_pod_pin_in_another_family_than_the_service_renders_fails() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "helm-prereqs/values/nico-core.yaml",
            "    perPodAnnotations:\n      - metallb.universe.tf/loadBalancerIPs: 10.10.126.195\n",
            "    ipFamilies: [IPv4]\n    perPodAnnotations:\n      - metallb.universe.tf/loadBalancerIPs: fd00:10:10:126::195\n",
        );
        let o = ex.run(metallb_rules);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("fd00:10:10:126::195 is IPv6 while the Service renders IPv4 only")),
            "{o:?}"
        );
    }

    /// A pool selected by its labels, by `matchLabels` or a `matchExpressions` operator,
    /// is held to the advertisement's aggregation length as MetalLB holds it.
    #[test]
    fn a_label_selected_pool_is_held_to_the_aggregation_length() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "kind: IPAddressPool\nmetadata:\n  name: vip-pool-external\n",
            "kind: IPAddressPool\nmetadata:\n  name: vip-pool-external\n  labels:\n    role: external\n",
        );
        ex.splice(
            METALLB,
            "  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
            "  aggregationLength: 24\n  ipAddressPoolSelectors:\n    - matchExpressions:\n        - { key: role, operator: In, values: [external] }\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}")
                .contains("aggregationLength 24 is shorter than IPAddressPool vip-pool-external"),
            "{e:#}"
        );
    }

    #[test]
    fn a_match_labels_selected_pool_is_held_to_the_aggregation_length() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "kind: IPAddressPool\nmetadata:\n  name: vip-pool-external\n",
            "kind: IPAddressPool\nmetadata:\n  name: vip-pool-external\n  labels:\n    role: external\n",
        );
        ex.splice(
            METALLB,
            "  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
            "  aggregationLength: 24\n  ipAddressPoolSelectors:\n    - matchLabels: { role: external }\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}")
                .contains("aggregationLength 24 is shorter than IPAddressPool vip-pool-external"),
            "{e:#}"
        );
        // A selector Kubernetes refuses is refused here, not read as matching every pool.
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
            "  ipAddressPoolSelectors:\n    - matchExpressions:\n        - { key: role, operator: NotIn, values: [] }\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}").contains("matchExpressions role NotIn has no values"),
            "{e:#}"
        );
        // A `matchLabels` that is no mapping is refused, not read as the open selector.
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
            "  ipAddressPoolSelectors:\n    - matchLabels: []\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}").contains("matchLabels is not a mapping of label to value"),
            "{e:#}"
        );
        // Two selectors spelling one `In` set in different orders are the same selector.
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
            "  ipAddressPoolSelectors:\n    - matchExpressions:\n        - { key: role, operator: In, values: [a, b] }\n    - matchExpressions:\n        - { key: role, operator: In, values: [b, a] }\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}").contains("lists the same ipAddressPoolSelectors entry twice"),
            "{e:#}"
        );
        // A value listed twice in one expression is refused as MetalLB refuses it.
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
            "  ipAddressPoolSelectors:\n    - matchExpressions:\n        - { key: role, operator: In, values: [external, external] }\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}").contains("matchExpressions role In lists a value twice"),
            "{e:#}"
        );
        // A flag that is no boolean is refused as MetalLB refuses it, not defaulted.
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "spec:\n  addresses:\n    - 10.10.126.194-10.10.126.207\n",
            "spec:\n  autoAssign: \"false\"\n  addresses:\n    - 10.10.126.194-10.10.126.207\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}")
                .contains("IPAddressPool vip-pool-internal autoAssign is not a boolean"),
            "{e:#}"
        );
        // A pool named twice is refused as MetalLB refuses it.
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
            "  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-internal\n    - vip-pool-external\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}").contains("names IPAddressPool vip-pool-internal twice"),
            "{e:#}"
        );
    }

    /// With every pool `autoAssign: false`, a Service pinning nothing gets no VIP: the row
    /// says so.
    #[test]
    fn pools_without_auto_assign_warn() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "spec:\n  addresses:\n    - 10.10.126.194-10.10.126.207\n",
            "spec:\n  autoAssign: false\n  addresses:\n    - 10.10.126.194-10.10.126.207\n",
        );
        ex.splice(
            METALLB,
            "spec:\n  addresses:\n    - 10.10.126.208/28\n",
            "spec:\n  autoAssign: false\n  addresses:\n    - 10.10.126.208/28\n",
        );
        let o = ex.run(metallb_rules);
        assert!(
            matches!(&o, Outcome::Warn { observed, .. } if observed.contains("every IPAddressPool has autoAssign: false")),
            "{o:?}"
        );
    }

    /// A pool selector with no requirement selects every pool: it counts as coverage, and
    /// its aggregation length is held against every pool.
    #[test]
    fn an_empty_pool_selector_selects_every_pool() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
            "  ipAddressPoolSelectors: [{}]\n",
        );
        assert!(
            matches!(ex.run(metallb_rules), Outcome::Pass(_)),
            "{:?}",
            ex.run(metallb_rules)
        );
        ex.splice(
            METALLB,
            "  ipAddressPoolSelectors: [{}]\n",
            "  aggregationLength: 16\n  ipAddressPoolSelectors: [{}]\n",
        );
        let e = ex.try_run(metallb_rules).expect_err("refused");
        assert!(
            format!("{e:#}").contains("aggregationLength 16 is shorter than IPAddressPool"),
            "{e:#}"
        );
    }

    /// A merge key in a MetalLB manifest is resolved as Kubernetes resolves it.
    #[test]
    fn merge_keys_in_metallb_manifests_are_resolved() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            METALLB,
            "spec:\n  addresses:\n    - 10.10.126.208/28\n",
            "spec:\n  <<: { addresses: [10.10.126.208/28] }\n",
        );
        let o = ex.run(metallb_rules);
        assert!(matches!(&o, Outcome::Pass(_)), "{o:?}");
    }

    #[test]
    fn a_vip_requesting_another_pool_fails() {
        let ex = Example::new();
        ex.splice(
            "helm-prereqs/values/nico-core.yaml",
            "metallb.universe.tf/loadBalancerIPs: 10.10.126.208   # external pool\n",
            "metallb.universe.tf/loadBalancerIPs: 10.10.126.208   # external pool\n      metallb.universe.tf/address-pool: vip-pool-internal\n",
        );
        let o = ex.run(metallb_rules);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("nico-api.externalService 10.10.126.208 requests IPAddressPool vip-pool-internal, which does not hand it out (MetalLB refuses the request)")),
            "{o:?}"
        );
        let ex = Example::new();
        ex.splice(
            "helm-prereqs/values/nico-core.yaml",
            "metallb.universe.tf/loadBalancerIPs: 10.10.126.208   # external pool\n",
            "metallb.universe.tf/loadBalancerIPs: 10.10.126.208   # external pool\n      metallb.universe.tf/address-pool: vip-pool-external\n",
        );
        assert!(
            !matches!(ex.run(metallb_rules), Outcome::Fail { .. }),
            "the pool that holds the VIP"
        );
    }

    /// MetalLB is set up in one mode: BGPPeers beside an L2Advertisement fail, as setup.sh's
    /// preflight refuses the manifest.
    #[test]
    fn both_announcement_modes_fail() {
        let ex = Example::new();
        let path = ex.path(METALLB);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(
            "---\napiVersion: metallb.io/v1beta1\nkind: L2Advertisement\nmetadata:\n  name: all\n  namespace: metallb-system\nspec: {}\n",
        );
        std::fs::write(&path, text).unwrap();
        let o = ex.run(metallb_rules);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("has both BGPPeers and an L2Advertisement; MetalLB is set up in one mode, BGP or L2")),
            "{o:?}"
        );
    }

    /// A pool with nothing to hand out is refused by the loader, naming the pool.
    /// Two BGPPeers of one name are one object too: refused, naming it.
    #[test]
    fn a_duplicate_peer_name_is_refused() {
        let ex = Example::new();
        ex.splice(
            METALLB,
            "          values: [sc1]\n---\n",
            "          values: [sc1]\n---\napiVersion: metallb.io/v1beta2\nkind: BGPPeer\nmetadata:\n  name: sc1-bgp-peer\n  namespace: metallb-system\nspec:\n  myASN: 4244766860\n  peerASN: 65000\n  peerAddress: 10.10.248.88\n---\n",
        );
        let err = ex.try_run(metallb_rules).unwrap_err();
        assert!(
            format!("{err:#}").contains("BGPPeer sc1-bgp-peer is defined twice"),
            "{err:#}"
        );
    }

    /// Two advertisements of one kind and name are one object too: refused, naming it.
    #[test]
    fn a_duplicate_advertisement_name_is_refused() {
        let ex = Example::new();
        ex.splice(
            METALLB,
            "spec:\n  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
            "spec:\n  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n---\napiVersion: metallb.io/v1beta1\nkind: BGPAdvertisement\nmetadata:\n  name: vip-advertisement\n  namespace: metallb-system\nspec:\n  ipAddressPools:\n    - vip-pool-internal\n",
        );
        let err = ex.try_run(metallb_rules).unwrap_err();
        assert!(
            format!("{err:#}").contains("BGPAdvertisement vip-advertisement is defined twice"),
            "{err:#}"
        );
    }

    /// A BGPAdvertisement naming a peer twice is refused as MetalLB refuses it, like a pool
    /// named twice; unique peers restrict the advertisement as before.
    #[test]
    fn a_peer_named_twice_in_an_advertisement_is_refused() {
        let ex = Example::new();
        ex.splice(
            METALLB,
            "spec:\n  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
            "spec:\n  peers: [leaf1, leaf1]\n  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
        );
        let err = ex.try_run(metallb_rules).unwrap_err();
        assert!(
            format!("{err:#}")
                .contains("BGPAdvertisement vip-advertisement names BGPPeer leaf1 twice, which MetalLB refuses"),
            "{err:#}"
        );
        ex.splice(
            METALLB,
            "  peers: [leaf1, leaf1]\n",
            "  peers: [leaf1, leaf2]\n",
        );
        assert!(ex.try_run(metallb_rules).is_ok());
    }

    /// Two IPAddressPool documents of one name are one object to Kubernetes, the second
    /// replacing the first: the manifest is refused before setup.sh applies it.
    #[test]
    fn a_duplicate_pool_name_is_refused() {
        let ex = Example::new();
        ex.splice(
            METALLB,
            "    - 10.10.126.208/28\n",
            "    - 10.10.126.208/28\n---\napiVersion: metallb.io/v1beta1\nkind: IPAddressPool\nmetadata:\n  name: vip-pool-external\n  namespace: metallb-system\nspec:\n  addresses:\n    - 10.10.126.224/28\n",
        );
        let err = ex.try_run(metallb_rules).unwrap_err();
        assert!(
            format!("{err:#}").contains("IPAddressPool vip-pool-external is defined twice"),
            "{err:#}"
        );
    }

    #[test]
    fn an_empty_pool_is_refused_naming_it() {
        let ex = Example::new();
        ex.splice(
            METALLB,
            "  addresses:\n    - 10.10.126.208/28\n",
            "  addresses: []\n",
        );
        let err = ex.try_run(metallb_rules).unwrap_err();
        assert!(
            format!("{err:#}").contains("IPAddressPool vip-pool-external has no addresses"),
            "{err:#}"
        );
    }

    #[test]
    fn metallb_outcomes() {
        struct Case {
            name: &'static str,
            /// `(file, from, to)`; the file is relative to the site definition.
            splices: &'static [(&'static str, &'static str, &'static str)],
            pass: bool,
            observed_has: &'static str,
        }
        let cases = [
            Case {
                name: "the fixture agrees with the example",
                splices: &[],
                pass: true,
                observed_has: "10 VIPs in 2 pools (vip-pool-internal, vip-pool-external); 3 of 3 peers match",
            },
            Case {
                name: "an entry overlapping another inside the VIP prefix fails naming both",
                splices: &[(
                    METALLB,
                    "    - 10.10.126.194-10.10.126.207\n",
                    "    - 10.10.126.194-10.10.126.207\n    - 10.10.126.200/30\n",
                )],
                pass: false,
                observed_has: "IPAddressPool vip-pool-internal 10.10.126.194-10.10.126.207 overlaps IPAddressPool vip-pool-internal 10.10.126.200/30",
            },
            Case {
                name: "adjacent entries do not overlap",
                splices: &[(
                    METALLB,
                    "    - 10.10.126.194-10.10.126.207\n",
                    "    - 10.10.126.194-10.10.126.200\n    - 10.10.126.201-10.10.126.207\n",
                )],
                pass: true,
                observed_has: "10 VIPs in 2 pools",
            },
            Case {
                name: "a loadBalancerIPs annotation MetalLB would refuse fails naming the Service",
                splices: &[(
                    "helm-prereqs/values/nico-core.yaml",
                    "metallb.universe.tf/loadBalancerIPs: 10.10.126.202\n",
                    "metallb.universe.tf/loadBalancerIPs: nonsense\n",
                )],
                pass: false,
                observed_has: "loadBalancerIPs MetalLB would refuse or not read: unbound.externalService `nonsense`",
            },
            Case {
                name: "an advertisement restricted to nodes that names another pool does not cover this one",
                splices: &[(
                    METALLB,
                    "    - vip-pool-internal\n    - vip-pool-external\n",
                    "    - vip-pool-external\n  nodeSelectors:\n    - matchLabels: { kubernetes.io/hostname: sc1 }\n",
                )],
                pass: false,
                observed_has: "IPAddressPool vip-pool-internal holds service VIPs but no BGPAdvertisement covers it",
            },
            Case {
                name: "a dual-stack pin split across two pools fails: a Service's addresses come from one",
                splices: &[
                    (
                        "helm-prereqs/values/nico-core.yaml",
                        "    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.10.126.202\n",
                        "    ipFamilyPolicy: RequireDualStack\n    ipFamilies: [IPv4, IPv6]\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.10.126.202,fd00:10:10:126::202\n",
                    ),
                    (
                        METALLB,
                        "    - 10.10.126.208/28\n",
                        "    - 10.10.126.208/28\n---\napiVersion: metallb.io/v1beta1\nkind: IPAddressPool\nmetadata:\n  name: vip-pool-v6\n  namespace: metallb-system\nspec:\n  addresses:\n    - fd00:10:10:126::/120\n",
                    ),
                ],
                pass: false,
                observed_has: "unbound.externalService pins 10.10.126.202 and fd00:10:10:126::202; no one IPAddressPool hands out all of them",
            },
            Case {
                name: "a pool restricted by serviceAllocation is not evaluated for the VIPs only it holds",
                splices: &[(
                    METALLB,
                    "  addresses:\n    - 10.10.126.194-10.10.126.207\n",
                    "  addresses:\n    - 10.10.126.194-10.10.126.207\n  serviceAllocation:\n    namespaces: [nico-rest]\n",
                )],
                pass: false,
                observed_has: "whose serviceAllocation restricts it to namespaces this check does not evaluate",
            },
            Case {
                name: "the DPF cluster VIP joins the VIPs when setup.sh renders its Service",
                splices: &[(
                    "site-def.yaml",
                    "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n",
                    "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    NICO_DPF_METALLB_POOL: vip-pool-internal\n",
                )],
                pass: true,
                observed_has: "11 VIPs in 2 pools",
            },
            Case {
                name: "a DPF cluster VIP outside every pool fails naming it",
                splices: &[(
                    "site-def.yaml",
                    "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n",
                    "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.230\n    NICO_DPF_METALLB_POOL: vip-pool-internal\n",
                )],
                pass: false,
                observed_has: "NICO_DPF_DPU_CLUSTER_VIP 10.10.126.230 outside every pool",
            },
            Case {
                name: "a DPF pool the configuration does not define fails naming it",
                splices: &[(
                    "site-def.yaml",
                    "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n",
                    "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    NICO_DPF_METALLB_POOL: no-such-pool\n",
                )],
                pass: false,
                observed_has: "NICO_DPF_METALLB_POOL names IPAddressPool no-such-pool, which the MetalLB configuration does not define",
            },
            Case {
                name: "a leftover DPF pool is not checked with an existing DPU cluster",
                splices: &[(
                    "site-def.yaml",
                    "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n",
                    "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    NICO_DPF_METALLB_POOL: no-such-pool\n    NICO_DPF_EXISTING_CLUSTER_KUBECONFIG: ~/.kube/dpu-cluster\n",
                )],
                pass: true,
                observed_has: "10 VIPs in 2 pools",
            },
            Case {
                name: "a peer selecting a controller the layout gives another session fails naming both",
                splices: &[(
                    METALLB,
                    "          values: [sc1]\n---\n",
                    "          values: [sc1, sc2]\n---\n",
                )],
                pass: false,
                observed_has: "BGPPeer sc1-bgp-peer also selects sc2, for which the layout expects no session with peerAddress 10.10.248.88",
            },
            Case {
                name: "a peer with no nodeSelectors runs from every controller and fails for the others",
                splices: &[(
                    METALLB,
                    "  peerAddress: 10.10.248.88\n  nodeSelectors:\n    - matchExpressions:\n        - key: kubernetes.io/hostname\n          operator: In\n          values: [sc1]\n",
                    "  peerAddress: 10.10.248.88\n",
                )],
                pass: false,
                observed_has: "BGPPeer sc1-bgp-peer has no nodeSelectors and so runs from sc2, for which the layout expects no session with peerAddress 10.10.248.88",
            },
            Case {
                name: "a peer the layout does not expect fails naming it",
                splices: &[(
                    METALLB,
                    "          values: [sc1]\n---\n",
                    "          values: [sc1]\n---\napiVersion: metallb.io/v1beta2\nkind: BGPPeer\nmetadata:\n  name: sc1-extra\n  namespace: metallb-system\nspec:\n  myASN: 4244766860\n  peerASN: 65000\n  peerAddress: 10.10.248.99\n  nodeSelectors:\n    - matchExpressions:\n        - key: kubernetes.io/hostname\n          operator: In\n          values: [sc1]\n---\n",
                )],
                pass: false,
                observed_has: "BGPPeer sc1-extra (peerAddress 10.10.248.99, peerASN 65000) matches no site controller session",
            },
            Case {
                name: "a pool narrowed so a VIP falls outside fails naming it",
                splices: &[(
                    METALLB,
                    "10.10.126.194-10.10.126.207",
                    "10.10.126.194-10.10.126.200",
                )],
                pass: false,
                observed_has: "unbound.externalService 10.10.126.202 outside every pool",
            },
            Case {
                name: "a peer ASN off the layout fails naming both",
                splices: &[(METALLB, "peerASN: 4244766862", "peerASN: 4244766865")],
                pass: false,
                observed_has: "sc2 (sc2-bgp-peer): peerASN 4244766865, layout says 4244766862",
            },
            Case {
                name: "plain-NIC controllers are compared with their ToR peers",
                splices: &[
                    (
                        "site-def.yaml",
                        "dpu-in-the-site-controllers: BF3 DPU in DPU mode",
                        "dpu-in-the-site-controllers: no DPU",
                    ),
                    (
                        "site-def.yaml",
                        "dpuSsh: { address: 10.10.248.55, user: ubuntu },",
                        "torPeers: [{ address: 10.10.248.1, asn: 65034 }], dpuSsh: { address: 10.10.248.55, user: ubuntu },",
                    ),
                ],
                pass: false,
                observed_has: "no BGPPeer for sc1 (10.10.248.1)",
            },
        ];
        for c in cases {
            let ex = Example::new();
            for (file, from, to) in c.splices {
                ex.splice(file, from, to);
            }
            let o = ex.run(metallb_rules);
            assert_eq!(
                matches!(o, Outcome::Pass(_)),
                c.pass,
                "{}: got {o:?}",
                c.name
            );
            let obs = observed(&o);
            assert!(obs.contains(c.observed_has), "{}: observed `{obs}`", c.name);
        }
    }

    #[test]
    fn plain_nic_controllers_stating_no_tor_peers_warn_instead_of_failing_every_peer() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "dpu-in-the-site-controllers: BF3 DPU in DPU mode",
            "dpu-in-the-site-controllers: no DPU",
        );
        let o = ex.run(metallb_rules);
        assert!(matches!(o, Outcome::Warn { .. }), "got {o:?}");
        let obs = observed(&o);
        assert!(obs.contains("3 peers not compared"), "observed `{obs}`");
        assert!(
            obs.contains(
                "no site controller states torPeers, so the 3 BGPPeers are not compared with the layout"
            ),
            "observed `{obs}`"
        );
        assert!(
            !obs.contains("matches no site controller session"),
            "observed `{obs}`"
        );
    }
}

/// `max_connections` the chart's Postgres is rendered with (`templates/postgresql.yaml`).
const POSTGRES_MAX_CONNECTIONS: u64 = 1024;
/// nico-api's `max_database_connections` when the TOML omits it (`cfg/file.rs`).
const CORE_MAX_CONNECTIONS: u64 = 1000;

/// A Kubernetes quantity in GiB: binary (`10Gi`, `1.5Gi`, `512Mi`, `1Ti`), decimal
/// (`10G`, `500M`), a decimal exponent (`8e9`) or bytes; `None` for a form this row does
/// not read (`10%`).
fn quantity_gi(text: &str) -> Option<f64> {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    // One optional `+` is part of the quantity grammar; a negative size is no size.
    let t = text.trim();
    let t = t.strip_prefix('+').unwrap_or(t);
    if t.starts_with(['+', '-']) {
        return None;
    }
    let (num, unit) = t.split_at(
        t.find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(t.len()),
    );
    let n: f64 = num.parse().ok()?;
    // `8e9` is a decimal exponent; `8E` is eight exa.
    if let Some(exp) = unit.strip_prefix(['e', 'E'])
        && let Ok(exp) = exp.parse::<i32>()
    {
        return Some(n * 10f64.powi(exp) / GIB);
    }
    let bytes = match unit {
        "" => 1.0,
        "n" => 1e-9,
        "u" => 1e-6,
        "m" => 1e-3,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "E" => 1e18,
        "Ki" => 1024.0,
        "Mi" => 1024.0 * 1024.0,
        "Gi" => GIB,
        "Ti" => GIB * 1024.0,
        "Pi" => GIB * 1024.0 * 1024.0,
        "Ei" => GIB * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some(n * bytes / GIB)
}

/// The sizes this row reads, for the message when a quantity is in another form.
const QUANTITY_FORMS: &str = "Ki to Ei, n to E, a decimal exponent (8e9) or bytes";

/// Three site controllers, and Postgres sized to the fleet by the sizing table.
fn site_controllers(ctx: &Ctx) -> eyre::Result<Outcome> {
    let controllers = ctx.sd.hosts.site_controllers.len();
    let hosts = ctx.sd.counts.hosts;
    let mut problems = Vec::new();
    let mut warnings = Vec::new();
    let mut observed = vec![format!("{controllers} controllers")];
    let mut fixes: Vec<&str> = Vec::new();
    let mut beyond_table = false;
    // The remedy of an instance-count warning; the other warnings are sizing ones, of the
    // helm-prereqs values or (`connections_low`) of the Core TOML.
    let mut instance_fix: Option<&str> = None;
    let mut connections_low = false;
    let mut connections_unsatisfiable = false;
    if controllers < 3 {
        problems.push(format!(
            "{controllers} site controllers, three are required"
        ));
        fixes.push("add a site controller");
    }

    let hv = collaterals::helm_prereqs_values(ctx)?;
    // The decision when pinned or implied; else what the values say, as the derived
    // reader reads it: `postgresql.enabled: false` is an external Postgres.
    let external = match ctx.decision("core-postgres") {
        Some(_) => ctx.decided("core-postgres", "External Postgres"),
        None => hv.bool("postgresql.enabled") == Some(false),
    };
    if external {
        observed.push("Postgres rows skipped: External Postgres".to_string());
    } else {
        let core = collaterals::core_values(ctx)?;
        let table = crate::sizing::table();
        let row = table.row_for(hosts);
        let instances = hv.u64("postgresql.instances");
        // A stated count in another shape is a mistake, not the default.
        if instances.is_none()
            && let Some(v) = hv.get("postgresql.instances")
        {
            problems.push(format!(
                "postgresql.instances {} is not a non-negative integer",
                serde_yaml::to_string(v)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            ));
        }
        // An omitted key is the chart's default (helm-prereqs/values.yaml), which the
        // row sizes like a stated value.
        // A stated value in another shape is a failure, not the default.
        // The shown text and the value read: a stated value is parsed as written.
        let mut or_default = |key: &str, default: &str| -> Option<(String, String)> {
            match hv.get(key) {
                None => Some((format!("{default} (chart default)"), default.to_string())),
                Some(v) => v
                    .as_str()
                    .map(str::to_string)
                    // A bare YAML integer is a byte count.
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
                    .map(|t| (t.clone(), t))
                    .or_else(|| {
                        problems.push(format!(
                            "{key} is neither a size nor a byte count in {}",
                            hv.name()
                        ));
                        None
                    }),
            }
        };
        let volume = or_default("postgresql.volumeSize", "10Gi");
        let memory = or_default("postgresql.resources.limits.memory", "16Gi");
        // Omitted, nico-api's own default applies (`max_database_connections`, 1000),
        // sized like a stated value; a stated value that is not a count is a failure.
        let connections = match core.toml.get("max_database_connections") {
            None => Some((CORE_MAX_CONNECTIONS, " (nico-api default)")),
            Some(v) => match v.as_integer() {
                Some(c) if c >= 0 => Some((c as u64, "")),
                _ => {
                    problems.push(format!(
                        "max_database_connections {v} is not a non-negative integer"
                    ));
                    None
                }
            },
        };
        observed.push(format!(
            "postgres {} instances, {}, {}, {} connections for {hosts} hosts",
            instances.map_or("?".to_string(), |i| i.to_string()),
            volume
                .as_ref()
                .map_or("volumeSize not a size", |(shown, _)| shown.as_str()),
            memory
                .as_ref()
                .map_or("memory limit not a size", |(shown, _)| shown.as_str()),
            connections.map_or("?".to_string(), |(c, how)| format!("{c}{how}")),
        ));
        if hv.bool("postgresql.enabled") == Some(false) {
            problems.push(format!(
                "postgresql.enabled is false in {} while core-postgres is not External Postgres",
                hv.name()
            ));
        }
        if let Some(i) = instances
            && i < 3
        {
            // The chart's default `synchronousMode: true` demands a synchronous replica,
            // so a lone instance accepts no write.
            let sync = hv.bool("postgresql.synchronousMode");
            if i == 0 {
                // The chart passes the count to the operator's `numberOfInstances` unchanged,
                // and the operator's defaults never raise it.
                problems.push(
                    "postgresql.instances 0 deploys no Postgres instance; Core has no database"
                        .to_string(),
                );
                fixes.push(
                    "set postgresql.instances to 3, or 1 with synchronousMode: false for a development site",
                );
            } else if i == 1 && sync != Some(false) {
                problems.push(format!(
                    "postgresql.instances 1 with synchronousMode {} blocks every write",
                    sync.map_or("absent (the chart defaults it to true)".to_string(), |b| {
                        b.to_string()
                    })
                ));
                fixes.push(
                    "set postgresql.instances to 3, or synchronousMode: false for a development site",
                );
            } else if i == 1 {
                warnings
                    .push("postgresql.instances 1: one instance is for development".to_string());
                instance_fix = Some("set postgresql.instances to 3 for a production site");
            } else {
                // Two keep a synchronous replica only until one fails.
                warnings.push(format!(
                    "postgresql.instances {i}: one failure leaves a lone instance with no replica"
                ));
                instance_fix =
                    Some("set postgresql.instances to 3 so a replica outlives one failure");
            }
        }
        // Shape and the chart's cap hold whatever the table says: a value the row cannot
        // read, or connections above what the chart's Postgres accepts, fail. A value below
        // the table's row warns, the row being a floor; a column the table leaves out, or a
        // host count beyond its last row, judges nothing.
        let floors = row.map(|r| (r.postgres_volume_gi, r.postgres_memory_gi, r.db_connections));
        if row.is_none() {
            beyond_table = true;
            warnings.push(format!(
                "{hosts} hosts is beyond the sizing table's last row ({} hosts)",
                table.last_max_hosts()
            ));
        }
        for (key, text, floor) in [
            (
                "postgresql.volumeSize",
                volume
                    .as_ref()
                    .map(|(shown, raw)| (shown.as_str(), raw.as_str())),
                floors.and_then(|f| f.0),
            ),
            (
                "postgresql.resources.limits.memory",
                memory
                    .as_ref()
                    .map(|(shown, raw)| (shown.as_str(), raw.as_str())),
                floors.and_then(|f| f.1),
            ),
        ] {
            match text.map(|(t, raw)| (t, quantity_gi(raw))) {
                Some((t, None)) => problems.push(format!(
                    "{key} {t} is not a quantity this row reads ({QUANTITY_FORMS})"
                )),
                Some((t, Some(v))) if floor.is_some_and(|f| v < f as f64) => {
                    warnings.push(format!(
                        "{key} {t} below the {}Gi the table gives {hosts} hosts",
                        floor.unwrap_or_default()
                    ));
                }
                _ => {}
            }
        }
        if let Some((c, how)) = connections {
            if let Some(min) = floors.and_then(|f| f.2)
                && c < min
            {
                // A floor past the chart's cap is one no value meets: the advice is then not
                // to raise the value to it.
                if min > POSTGRES_MAX_CONNECTIONS {
                    warnings.push(format!(
                        "max_database_connections {c}{how} below the {min} the table gives {hosts} hosts, a floor above the {POSTGRES_MAX_CONNECTIONS} the chart's Postgres accepts, so no value satisfies both"
                    ));
                    connections_unsatisfiable = true;
                } else {
                    warnings.push(format!(
                        "max_database_connections {c}{how} below the {min} the table gives {hosts} hosts"
                    ));
                }
                connections_low = true;
            }
            if c > POSTGRES_MAX_CONNECTIONS {
                problems.push(format!(
                    "max_database_connections {c} above the {POSTGRES_MAX_CONNECTIONS} the chart's Postgres accepts"
                ));
                fixes.push(
                    "lower max_database_connections in the Core TOML to the chart's Postgres max_connections",
                );
            }
        }
        // Which table judged it, in the observed text; the status follows the values.
        observed.push(if table.is_placeholder() {
            "sizing table is the placeholder".to_string()
        } else {
            format!("sizing table from {}", table.source)
        });
    }

    let observed = observed.join("; ");
    if !problems.is_empty() {
        // Each remedy above answers one problem; any other problem names its own value.
        if problems.len() > fixes.len() {
            fixes.push("correct the Postgres value named in the helm-prereqs values");
        }
        return Ok(Outcome::Fail {
            observed: format!("{observed}; {}", problems.join("; ")),
            fix: fixes.join("; "),
        });
    }
    if !warnings.is_empty() {
        let mut fix: Vec<String> = instance_fix.map(str::to_string).into_iter().collect();
        if connections_low {
            fix.push(if connections_unsatisfiable {
                "raise the chart's Postgres max_connections, or give --sizing-table a table measured for this fleet whose connection floor the chart can hold".to_string()
            } else {
                "raise max_database_connections in the Core TOML to the table's row".to_string()
            });
        }
        // Every other warning is a helm-prereqs sizing one. No row covers the fleet: no
        // value raises it into one.
        if warnings.len() > usize::from(instance_fix.is_some()) + usize::from(connections_low) {
            fix.push(if beyond_table {
                format!(
                    "give --sizing-table a table whose last row covers {hosts} hosts, measured on a fleet of that size; the values are judged against the rows that exist"
                )
            } else {
                "raise the value in the helm-prereqs values to the table's row (register/sizing.yaml, or the file given with --sizing-table)".to_string()
            });
        }
        return Ok(Outcome::Warn {
            observed: format!("{observed}; {}", warnings.join("; ")),
            fix: fix.join("; "),
        });
    }
    Ok(Outcome::Pass(observed))
}

/// A prefix as a collateral states it, with the file and key that hold it.
struct Stated {
    label: String,
    /// The file's name, for messages; two files may share it.
    file: String,
    /// Which file, for the same-file rule.
    source: u8,
    /// The logical network, for the declarations two files make of one network (the VPC
    /// loopback pool the ISO builder mirrors from the TOML); `None` for every other.
    kind: Option<&'static str>,
    prefix: IpNet,
    gateway: Option<IpAddr>,
}

fn overlaps(a: &IpNet, b: &IpNet) -> bool {
    a.contains(&b.network()) || b.contains(&a.network())
}

/// Every prefix the collaterals state: aligned, pairwise disjoint, gateways inside.
fn prefixes(ctx: &Ctx) -> eyre::Result<Outcome> {
    let mut stated: Vec<Stated> = Vec::new();
    let mut files: u8 = 0;

    if let Some(cp) = collaterals::cp_dpu_site_yaml_if_dpu(ctx)? {
        files += 1;
        let file = cp
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        for (key, p) in [
            (
                "forgeControlPlanePrefix",
                cp.site.forge_control_plane_prefix,
            ),
            ("forgeServiceVipPrefix", cp.site.forge_service_vip_prefix),
            ("forgeDpuLoopbackPrefix", cp.site.forge_dpu_loopback_prefix),
            (
                "fnn.vpcVrfLoopbackPrefix",
                cp.site.fnn.as_ref().and_then(|f| f.vpc_vrf_loopback_prefix),
            ),
        ] {
            if let Some(prefix) = p {
                stated.push(Stated {
                    label: key.to_string(),
                    file: file.clone(),
                    source: files,
                    kind: match key {
                        "fnn.vpcVrfLoopbackPrefix" => Some("vpc-dpu-lo"),
                        "forgeDpuLoopbackPrefix" => Some("dpu-loopback"),
                        _ => None,
                    },
                    prefix,
                    gateway: None,
                });
            }
        }
    }

    let core = collaterals::core_values(ctx)?;
    files += 1;
    let core_name = core
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for (table, entries) in [
        ("networks", core.toml.get("networks")),
        ("pools", core.toml.get("pools")),
    ] {
        for (name, def) in entries
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
        {
            // `prefix` and `prefix_v6` are read on their own: an IPv6-only table has the
            // second alone.
            let prefix = match def.get("prefix").and_then(toml::Value::as_str) {
                None => None,
                Some(p) => match p.parse::<IpNet>() {
                    Ok(p) => Some(p),
                    Err(_) => {
                        return Ok(Outcome::Fail {
                            observed: format!(
                                "[{table}.{name}] prefix {p} in {core_name} is not a CIDR"
                            ),
                            fix: "write the prefix as address/length".to_string(),
                        });
                    }
                },
            };
            let gateway = match def.get("gateway").and_then(toml::Value::as_str) {
                None => None,
                Some(g) => match g.parse() {
                    Ok(ip) => Some(ip),
                    Err(_) => {
                        return Ok(Outcome::Fail {
                            observed: format!(
                                "[{table}.{name}] gateway {g} in {core_name} is not an address"
                            ),
                            fix: "write the gateway as an IP address".to_string(),
                        });
                    }
                },
            };
            // A network table's type names the planned segment it may declare, for both of
            // its prefixes.
            let kind = match (table, name.as_str()) {
                ("pools", "vpc-dpu-lo") => Some("vpc-dpu-lo"),
                ("pools", "lo-ip") => Some("lo-ip"),
                ("networks", _) => match def.get("type").and_then(toml::Value::as_str) {
                    Some("admin") => Some("admin"),
                    Some("hostinband") => Some("hostinband"),
                    Some("underlay") => Some("underlay"),
                    _ => None,
                },
                _ => None,
            };
            if let Some(prefix) = prefix {
                stated.push(Stated {
                    label: format!("[{table}.{name}]"),
                    file: core_name.clone(),
                    source: files,
                    kind,
                    prefix,
                    gateway,
                });
            }
            // A dual-stack segment's IPv6 prefix joins the matrix; Core keeps no gateway for
            // it (the DHCPv6 link address may lie outside it).
            if let Some(p6) = def.get("prefix_v6").and_then(toml::Value::as_str) {
                let Ok(prefix) = p6.parse::<IpNet>() else {
                    return Ok(Outcome::Fail {
                        observed: format!(
                            "[{table}.{name}] prefix_v6 {p6} in {core_name} is not a CIDR"
                        ),
                        fix: "write the prefix as address/length".to_string(),
                    });
                };
                stated.push(Stated {
                    label: format!("[{table}.{name}] prefix_v6"),
                    file: core_name.clone(),
                    source: files,
                    kind,
                    prefix,
                    gateway: None,
                });
            }
        }
    }

    let mut problems: Vec<String> = Vec::new();
    // `[pools.vpc-dpu-lo]` written as ranges: each must lie inside the planned VPC VRF
    // loopback prefix (the prefix form is compared by `config.sitedef.agreement`).
    if let Some(fnn) = &ctx.sd.network.fnn
        && let IpNet::V4(p) = fnn.vpc_vrf_loopback_prefix
        && core
            .toml
            .get("pools")
            .and_then(|pools| pools.get("vpc-dpu-lo"))
            .is_some_and(|pool| pool.get("ranges").is_some())
        && let Some(spans) = pool_spans(&core.toml, "vpc-dpu-lo")
    {
        let (lo, hi) = (u32::from(p.network()), u32::from(p.broadcast()));
        for (a, b) in spans {
            if a < lo || b > hi {
                problems.push(format!(
                    "[pools.vpc-dpu-lo] range {}-{} ({core_name}) outside network.fnn.vpcVrfLoopbackPrefix {p}",
                    std::net::Ipv4Addr::from(a),
                    std::net::Ipv4Addr::from(b)
                ));
            }
        }
    }
    if let Some(m) = collaterals::metallb_config(ctx)? {
        files += 1;
        let m_name = m
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // MetalLB pools are carved out of the service VIP prefix of their family: each must
        // lie inside it, and none joins the disjointness matrix.
        let n = &ctx.sd.network;
        for pool in &m.pools {
            for a in &pool.addresses {
                let (entry, first, last) = match a {
                    collaterals::Addresses::Net(prefix) => {
                        if prefix.addr() != prefix.network() {
                            problems.push(format!(
                                "IPAddressPool {} {prefix} ({m_name}) is not aligned to its mask",
                                pool.name
                            ));
                        }
                        (prefix.to_string(), prefix.network(), prefix.broadcast())
                    }
                    collaterals::Addresses::Range(first, last) => {
                        (format!("{first}-{last}"), *first, *last)
                    }
                };
                match n.service_vip_prefix(&first) {
                    Some((_, p)) if p.contains(&first) && p.contains(&last) => {}
                    Some((field, p)) => problems.push(format!(
                        "IPAddressPool {} {entry} ({m_name}) outside {field} {p}",
                        pool.name
                    )),
                    None => problems.push(format!(
                        "IPAddressPool {} {entry} ({m_name}) is IPv6 while forgeServiceVipPrefixV6 is absent",
                        pool.name
                    )),
                }
            }
        }
    }

    let k = &ctx.sd.network.kubernetes;
    files += 1;
    // Without a CP-DPU yaml stating it (a plain-NIC site), the plan's service VIP prefix
    // joins the matrix itself: a Core network over it is an overlap all the same.
    if !stated.iter().any(|s| s.label == "forgeServiceVipPrefix") {
        stated.push(Stated {
            label: "forgeServiceVipPrefix".to_string(),
            file: "site-def.yaml".to_string(),
            source: files,
            kind: None,
            prefix: ctx.sd.network.forge_service_vip_prefix,
            gateway: None,
        });
    }
    // No CP-DPU yaml states the IPv6 pool; the plan's own value joins the matrix.
    if let Some(p6) = ctx.sd.network.forge_service_vip_prefix_v6 {
        stated.push(Stated {
            label: "forgeServiceVipPrefixV6".to_string(),
            file: "site-def.yaml".to_string(),
            source: files,
            kind: None,
            prefix: p6,
            gateway: None,
        });
    }
    for (key, prefix) in [
        ("kubernetes.podCidr", k.pod_cidr),
        ("kubernetes.serviceCidr", k.service_cidr),
    ] {
        stated.push(Stated {
            label: key.to_string(),
            file: "site-def.yaml".to_string(),
            source: files,
            kind: None,
            prefix,
            gateway: None,
        });
    }
    // The tenant overlay space: a Core network inside it is an overlap the gate cannot see
    // (the TOML's `site_fabric_prefixes` mirrors it, compared by `config.sitedef.agreement`
    // and kept out of the matrix so the mirror is not a second network).
    for (i, p) in ctx.sd.network.forge_overlay_prefixes.iter().enumerate() {
        stated.push(Stated {
            label: format!("forgeOverlayPrefixes[{i}]"),
            file: "site-def.yaml".to_string(),
            source: files,
            kind: None,
            prefix: *p,
            gateway: None,
        });
    }
    // The planned segments join the matrix where no Core table declares them: the admin
    // table at the admin segment's prefix, a `hostinband` table (or the rack's `underlay`
    // table, as the example lays it out) at a hostInband segment's. A table of another type
    // at the same prefix is another network over the segment, an overlap like a wider one;
    // no table declares the BMC or control-plane OOB segments.
    let segs = &ctx.sd.network.segments;
    let mut planned: Vec<(String, IpNet, &[&str])> =
        vec![("segments.admin".to_string(), segs.admin.prefix, &["admin"])];
    planned.extend(
        segs.control_plane_oob_labelled()
            .into_iter()
            .map(|(suffix, o)| {
                (
                    format!("segments.controlPlaneOob{suffix}"),
                    o.prefix,
                    &[][..],
                )
            }),
    );
    planned.extend(segs.managed_host_bmc.iter().map(|s| {
        (
            format!("segments.managedHostBmc[{}]", s.switch_name),
            s.prefix,
            &[][..],
        )
    }));
    planned.extend(segs.host_inband.iter().map(|s| {
        (
            format!("segments.hostInband[{}]", s.name),
            s.prefix,
            &["hostinband", "underlay"][..],
        )
    }));
    for (label, prefix, declared_by) in planned {
        if stated
            .iter()
            .any(|s| s.prefix == prefix && s.kind.is_some_and(|k| declared_by.contains(&k)))
        {
            continue;
        }
        stated.push(Stated {
            label,
            file: "site-def.yaml".to_string(),
            source: files,
            kind: None,
            prefix,
            gateway: None,
        });
    }

    for s in &stated {
        if s.prefix.addr() != s.prefix.network() {
            problems.push(format!(
                "{} {} ({}) is not aligned to its mask",
                s.label, s.prefix, s.file
            ));
        }
        // Core keeps a legacy IPv4 `gateway` beside an IPv6-only prefix and does not apply
        // it there, so only a gateway of the prefix's own family has to lie inside it.
        if let Some(g) = s.gateway
            && !s.prefix.contains(&g)
            && !(matches!(s.prefix, IpNet::V6(_)) && g.is_ipv4())
        {
            problems.push(format!(
                "{} gateway {g} outside {} ({})",
                s.label, s.prefix, s.file
            ));
        }
    }
    // The same prefix twice in one file is a collision, reported once here. Across files
    // it is one prefix only for two declarations of the same logical network (agreement
    // decides whether they should be equal); equal prefixes of unrelated networks overlap
    // like any other pair.
    let mut distinct: Vec<&Stated> = Vec::new();
    for (i, s) in stated.iter().enumerate() {
        if let Some(d) = stated[..i]
            .iter()
            .find(|d| d.prefix == s.prefix && d.source == s.source)
        {
            problems.push(format!(
                "{} {} ({}) duplicates {} in the same file",
                s.label, s.prefix, s.file, d.label
            ));
        }
        let same = |d: &&Stated| {
            d.prefix == s.prefix && (d.source == s.source || (d.kind.is_some() && d.kind == s.kind))
        };
        if !distinct.iter().any(same) {
            distinct.push(s);
        }
    }
    // The managed loopback pool may lie inside the controllers' loopback prefix beyond
    // the addresses the ISO builder gives them (the gate and the pools row hold it to
    // those): with the pool clear of them, that pair is no overlap.
    let controllers = if ctx.decided("dpu-in-the-site-controllers", "no DPU") {
        0
    } else {
        ctx.sd.hosts.site_controllers.len() as u32
    };
    // Whether `pool` hands out none of the controllers' addresses `base + i`.
    let clear_of = |pool: &str, base: u32, taken: std::ops::Range<u32>| {
        pool_spans(&core.toml, pool).is_some_and(|spans| {
            !taken.into_iter().any(|i| {
                base.checked_add(i)
                    .is_some_and(|ip| spans.iter().any(|(a, b)| (*a..=*b).contains(&ip)))
            })
        })
    };
    let lo_ip_clear = match ctx.sd.network.forge_dpu_loopback_prefix {
        IpNet::V4(cp) => clear_of("lo-ip", u32::from(cp.network()), 1..controllers + 1),
        IpNet::V6(_) => false,
    };
    // Likewise `[pools.vpc-dpu-lo]` written as a prefix inside the planned VPC VRF loopback
    // prefix, clear of the controllers' addresses (the first ones, from the network
    // address): the plan's own space, not another network.
    let vpc_lo_clear = match ctx
        .sd
        .network
        .fnn
        .as_ref()
        .map(|f| f.vpc_vrf_loopback_prefix)
    {
        Some(IpNet::V4(p)) => clear_of("vpc-dpu-lo", u32::from(p.network()), 0..controllers),
        _ => false,
    };
    let exempt = |a: &Stated, b: &Stated| {
        (lo_ip_clear
            && matches!(
                (a.kind, b.kind),
                (Some("lo-ip"), Some("dpu-loopback")) | (Some("dpu-loopback"), Some("lo-ip"))
            ))
            || (vpc_lo_clear
                && a.kind == Some("vpc-dpu-lo")
                && b.kind == Some("vpc-dpu-lo")
                && (a.prefix.contains(&b.prefix) || b.prefix.contains(&a.prefix)))
    };
    // `[pools.lo-ip]` written as ranges enters no prefix: its spans are held against every
    // other network the same way, the controllers' loopback prefix excepted when clear.
    if core
        .toml
        .get("pools")
        .and_then(|p| p.get("lo-ip"))
        .is_some_and(|p| p.get("prefix").is_none())
        && let Some(spans) = pool_spans(&core.toml, "lo-ip")
    {
        for st in &distinct {
            if st.kind == Some("dpu-loopback") && lo_ip_clear {
                continue;
            }
            if let IpNet::V4(p) = st.prefix {
                let (lo, hi) = (u32::from(p.network()), u32::from(p.broadcast()));
                for (a, b) in spans.iter().filter(|(a, b)| *a <= hi && *b >= lo) {
                    problems.push(format!(
                        "[pools.lo-ip] range {}-{} ({core_name}) overlaps {} {} ({})",
                        std::net::Ipv4Addr::from(*a),
                        std::net::Ipv4Addr::from(*b),
                        st.label,
                        st.prefix,
                        st.file
                    ));
                }
            }
        }
    }
    for (i, a) in distinct.iter().enumerate() {
        for b in &distinct[i + 1..] {
            if overlaps(&a.prefix, &b.prefix) && !exempt(a, b) {
                problems.push(format!(
                    "{} {} ({}) overlaps {} {} ({})",
                    a.label, a.prefix, a.file, b.label, b.prefix, b.file
                ));
            }
        }
    }

    if problems.is_empty() {
        Ok(Outcome::Pass(format!(
            "{} prefixes from {files} files, {} distinct, disjoint",
            stated.len(),
            distinct.len()
        )))
    } else {
        Ok(Outcome::Fail {
            observed: problems.join("; "),
            fix: "correct the prefix in the file named".to_string(),
        })
    }
}

/// One value stated in both the site definition and a collateral.
struct Pair {
    key: String,
    site_def: String,
    file: String,
    file_key: String,
    collateral: String,
}

fn pair(
    pairs: &mut Vec<Pair>,
    key: &str,
    sd: impl ToString,
    file: &str,
    file_key: &str,
    value: Option<impl ToString>,
) {
    if let Some(v) = value {
        pairs.push(Pair {
            key: key.to_string(),
            site_def: sd.to_string(),
            file: file.to_string(),
            file_key: file_key.to_string(),
            collateral: v.to_string(),
        });
    }
}

/// A value with every comma-separated address or prefix in its canonical text, so
/// `fd00:0:0:0::/64` in a collateral equals the site definition's `fd00::/64`, and the
/// parts in sorted order, so two files listing the same ranges or servers differently
/// agree; anything else is compared as written.
fn canonical(value: &str) -> String {
    let mut parts: Vec<String> = value
        .split(',')
        .map(|part| {
            let part = part.trim();
            if let Ok(net) = part.parse::<IpNet>() {
                net.to_string()
            } else if let Ok(addr) = part.parse::<IpAddr>() {
                addr.to_string()
            } else {
                part.to_string()
            }
        })
        .collect();
    parts.sort();
    parts.join(", ")
}

/// The `prefix` of `[pools.<name>]` when it is present and not an IPv4 CIDR: a mistake in
/// one of Core's IPv4 pools, not an absent pool.
fn pool_prefix_not_ipv4(t: &toml::Table, name: &str) -> Option<String> {
    let p = t
        .get("pools")?
        .get(name)?
        .get("prefix")?
        .as_str()
        .map_or_else(|| "(not a string)".to_string(), str::to_string);
    (!matches!(p.parse::<IpNet>(), Ok(IpNet::V4(_)))).then_some(p)
}

/// IPv4 spans sorted and merged where they touch or overlap, as `first-last` entries.
fn spans_text(spans: &[(u32, u32)]) -> String {
    let mut spans: Vec<(u32, u32)> = spans.iter().filter(|(a, b)| a <= b).copied().collect();
    spans.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (a, b) in spans {
        match merged.last_mut() {
            Some((_, e)) if a <= e.saturating_add(1) => *e = (*e).max(b),
            _ => merged.push((a, b)),
        }
    }
    merged
        .iter()
        .map(|(a, b)| {
            format!(
                "{}-{}",
                std::net::Ipv4Addr::from(*a),
                std::net::Ipv4Addr::from(*b)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Addresses `[pools.<name>]` can hand out: every address of its `prefix`, or the distinct
/// addresses of its inclusive IPv4 `ranges` (an overlap counted once, a reversed range
/// none); `None` when the TOML has no such pool.
fn pool_capacity(t: &toml::Table, name: &str) -> Option<u64> {
    let pool = t.get("pools")?.get(name)?;
    // Core's IPv4 pools: a prefix of another family hands out nothing here (the pools row
    // reports it through `pool_prefix_not_ipv4`).
    if let Some(IpNet::V4(prefix)) = pool
        .get("prefix")
        .and_then(toml::Value::as_str)
        .and_then(|p| p.parse::<IpNet>().ok())
    {
        return Some(addresses(&IpNet::V4(prefix)));
    }
    let mut spans = pool_spans(t, name)?;
    spans.sort_unstable();
    let mut total = 0u64;
    let mut open: Option<(u32, u32)> = None;
    for (start, end) in spans {
        match open {
            Some((s, e)) if start <= e.saturating_add(1) => open = Some((s, e.max(end))),
            Some((s, e)) => {
                total += u64::from(e - s) + 1;
                open = Some((start, end));
            }
            None => open = Some((start, end)),
        }
    }
    if let Some((s, e)) = open {
        total += u64::from(e - s) + 1;
    }
    Some(total)
}

/// The IPv4 addresses a TOML pool hands out, as closed `(first, last)` spans: the prefix as
/// one span, else each `ranges` entry in file order (a malformed or reversed one left out;
/// `pool_range_faults` names them).
fn pool_spans(t: &toml::Table, name: &str) -> Option<Vec<(u32, u32)>> {
    let pool = t.get("pools")?.get(name)?;
    if let Some(IpNet::V4(prefix)) = pool
        .get("prefix")
        .and_then(toml::Value::as_str)
        .and_then(|p| p.parse::<IpNet>().ok())
    {
        return Some(vec![(
            u32::from(prefix.network()),
            u32::from(prefix.broadcast()),
        )]);
    }
    let ranges = pool.get("ranges")?.as_array()?;
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for r in ranges {
        let ip = |k: &str| {
            r.get(k)
                .and_then(toml::Value::as_str)
                .and_then(|a| a.parse::<std::net::Ipv4Addr>().ok())
                .map(u32::from)
        };
        // A malformed or reversed entry is the pools row's finding (`pool_range_faults`);
        // the entries beside it still count.
        if let (Some(start), Some(end)) = (ip("start"), ip("end"))
            && start <= end
        {
            spans.push((start, end));
        }
    }
    Some(spans)
}

/// What is wrong with a TOML pool's `ranges` entries, each named by index and field: an
/// endpoint missing or no IPv4 address, or a start above its end.
fn pool_range_faults(t: &toml::Table, name: &str) -> Vec<String> {
    let mut faults = Vec::new();
    let Some(ranges) = t
        .get("pools")
        .and_then(|p| p.get(name))
        .and_then(|p| p.get("ranges"))
    else {
        return faults;
    };
    // A present `ranges` that is no array reads as no range at all: named, not left out.
    let Some(ranges) = ranges.as_array() else {
        faults.push(format!(
            "[pools.{name}] ranges is {}, not an array of {{ start, end }} tables",
            crate::toml_keys::type_name(ranges)
        ));
        return faults;
    };
    for (i, r) in ranges.iter().enumerate() {
        let mut ends: [Option<std::net::Ipv4Addr>; 2] = [None, None];
        for (slot, key) in ends.iter_mut().zip(["start", "end"]) {
            match r.get(key) {
                None => faults.push(format!("[pools.{name}] ranges[{i}] has no {key}")),
                Some(v) => match v.as_str().map(str::parse::<std::net::Ipv4Addr>) {
                    Some(Ok(ip)) => *slot = Some(ip),
                    _ => faults.push(format!(
                        "[pools.{name}] ranges[{i}] {key} {v} is not an IPv4 address"
                    )),
                },
            }
        }
        if let [Some(start), Some(end)] = ends
            && start > end
        {
            faults.push(format!(
                "[pools.{name}] ranges[{i}] start {start} is above its end {end}"
            ));
        }
    }
    faults
}

/// Whether `prefix` lies entirely inside the union of `covers`: one entry contains it, or
/// both halves are covered in turn. A half no entry overlaps ends the search at once, so
/// the walk visits only the pieces the entries touch.
fn covered_by(prefix: &IpNet, covers: &[IpNet]) -> bool {
    if covers.iter().any(|c| c.contains(prefix)) {
        return true;
    }
    if !covers.iter().any(|c| overlaps(c, prefix)) || prefix.prefix_len() >= prefix.max_prefix_len()
    {
        return false;
    }
    prefix
        .subnets(prefix.prefix_len() + 1)
        .is_ok_and(|halves| halves.into_iter().all(|h| covered_by(&h, covers)))
}

/// Every range of a TOML pool as `start..end`, comma-joined, so a pool split into pieces
/// does not read as one continuous range.
fn toml_ranges(t: &toml::Table, pool: &str) -> Option<String> {
    let ranges = t.get("pools")?.get(pool)?.get("ranges")?.as_array()?;
    let parts: Vec<String> = ranges
        .iter()
        .filter_map(|r| {
            Some(format!(
                "{}..{}",
                r.get("start")?.as_str()?,
                r.get("end")?.as_str()?
            ))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Every quantity the site definition and a collateral both state, compared.
fn agreement(ctx: &Ctx) -> eyre::Result<Outcome> {
    let sd = ctx.sd;
    let n = &sd.network;
    let mut pairs: Vec<Pair> = Vec::new();
    let mut files = 0;
    // The CP-DPU yaml's `siteControllerRoutesAsn`, compared with the TOML below.
    let mut cp_routes_asn: Option<(String, u32)> = None;

    if let Some(cp) = collaterals::cp_dpu_site_yaml_if_dpu(ctx)? {
        files += 1;
        let f = cp
            .path
            .file_name()
            .map(|x| x.to_string_lossy().into_owned())
            .unwrap_or_default();
        let c = &cp.site;
        pair(
            &mut pairs,
            "network.datacenterAsn",
            n.datacenter_asn,
            &f,
            "datacenterAsn",
            c.datacenter_asn,
        );
        // The builder peers every DPU with `bgpAsnStart` and gives node i `bgpAsnStart + i`:
        // that is the MetalLB ASN, `asnLayout.siteControllerRoutes` at a site that did not
        // follow the convention. `siteControllerRoutesAsn` is the ASN half of the route
        // target tagging site-controller routes; the TOML's imports say what that is.
        pair(
            &mut pairs,
            "the MetalLB ASN (asnLayout.siteControllerRoutes or bgpAsnStart)",
            n.site_controller_routes_asn(),
            &f,
            "bgpAsnStart",
            c.bgp_asn_start,
        );
        cp_routes_asn = c.site_controller_routes_asn.map(|a| (f.clone(), a));
        // The builder gives the DPU of the node at sorted position p the ASN
        // `bgpAsnStart + p + 1` and takes no other: an `asnLayout.siteControllers`
        // override it cannot render is a MetalLB peer ASN no DPU uses.
        if let Some(start) = c.bgp_asn_start {
            let mut nodes: Vec<&collaterals::CpDpuNode> = c.site_controller_nodes.iter().collect();
            nodes.sort_by_key(|x| x.node_id);
            for (pos, node) in nodes.iter().enumerate() {
                let Some(id) = node.node_id else { continue };
                let rendered = u64::from(start) + pos as u64 + 1;
                pair(
                    &mut pairs,
                    &format!(
                        "nodeId {id}'s ASN (asnLayout.siteControllers, else bgpAsnStart + {id})"
                    ),
                    n.site_controller_asn(id),
                    &f,
                    &format!(
                        "bgpAsnStart + {}, which the builder renders for nodeId {id}",
                        pos + 1
                    ),
                    Some(rendered),
                );
            }
        }
        pair(
            &mut pairs,
            "network.siteControllerMtuSize",
            n.site_controller_mtu_size,
            &f,
            "siteControllerMtuSize",
            c.site_controller_mtu_size,
        );
        pair(
            &mut pairs,
            "network.nameServer",
            n.name_server,
            &f,
            "nameServer",
            c.name_server,
        );
        pair(
            &mut pairs,
            "network.forgeControlPlanePrefix",
            n.forge_control_plane_prefix,
            &f,
            "forgeControlPlanePrefix",
            c.forge_control_plane_prefix,
        );
        pair(
            &mut pairs,
            "network.forgeServiceVipPrefix",
            n.forge_service_vip_prefix,
            &f,
            "forgeServiceVipPrefix",
            c.forge_service_vip_prefix,
        );
        pair(
            &mut pairs,
            "network.forgeDpuLoopbackPrefix",
            n.forge_dpu_loopback_prefix,
            &f,
            "forgeDpuLoopbackPrefix",
            c.forge_dpu_loopback_prefix,
        );
        if let (Some(sf), Some(cf)) = (&n.fnn, &c.fnn) {
            pair(
                &mut pairs,
                "network.fnn.controlPlaneVni",
                sf.control_plane_vni,
                &f,
                "fnn.controlPlaneVni",
                cf.control_plane_vni,
            );
            pair(
                &mut pairs,
                "network.fnn.vpcVrfLoopbackPrefix",
                sf.vpc_vrf_loopback_prefix,
                &f,
                "fnn.vpcVrfLoopbackPrefix",
                cf.vpc_vrf_loopback_prefix,
            );
            for (name, file_key, value) in [
                (
                    "managedNodeBmc",
                    "fnn.commonManagedNodeBmcRouteTarget",
                    cf.common_managed_node_bmc_route_target,
                ),
                (
                    "siteController",
                    "fnn.commonSiteControllerRouteTarget",
                    cf.common_site_controller_route_target,
                ),
                (
                    "adminNetwork",
                    "fnn.commonAdminNetworkTarget",
                    cf.common_admin_network_target,
                ),
            ] {
                if let Some(rt) = sf.route_targets.get(name) {
                    pair(
                        &mut pairs,
                        &format!("network.fnn.routeTargets.{name}"),
                        rt,
                        &f,
                        file_key,
                        value,
                    );
                }
            }
            if let Some(imports) = cf
                .route_targets_to_import
                .as_ref()
                .and_then(serde_yaml::Value::as_mapping)
            {
                let keys: Vec<String> = imports
                    .keys()
                    .filter_map(|k| k.as_str().map(str::to_string))
                    .collect();
                // Which targets the control-plane DPU imports beyond the three common
                // ones is the site's design; each one it names has to be a target the
                // site definition knows.
                for key in &keys {
                    let known = sf
                        .route_targets
                        .iter()
                        .find(|(_, rt)| format!("{}:{rt}", n.datacenter_asn) == *key);
                    match known {
                        Some((name, _)) => pair(
                            &mut pairs,
                            &format!("network.fnn.routeTargets.{name}"),
                            key,
                            &f,
                            "fnn.routeTargetsToImport",
                            Some(key.clone()),
                        ),
                        None => pair(
                            &mut pairs,
                            "network.fnn.routeTargets",
                            format!("no entry {key}"),
                            &f,
                            "fnn.routeTargetsToImport",
                            Some(key.clone()),
                        ),
                    }
                }
            }
        }
        let mut sd_ids: Vec<u32> = sd
            .hosts
            .site_controllers
            .iter()
            .map(|s| s.node_id)
            .collect();
        let mut cp_ids: Vec<u32> = c
            .site_controller_nodes
            .iter()
            .filter_map(|x| x.node_id)
            .collect();
        sd_ids.sort_unstable();
        cp_ids.sort_unstable();
        let render = |ids: &[u32]| {
            ids.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",")
        };
        pair(
            &mut pairs,
            "siteControllers nodeIds",
            render(&sd_ids),
            &f,
            "siteControllerNodes[].nodeId",
            Some(render(&cp_ids)),
        );
        for node in &c.site_controller_nodes {
            let Some(id) = node.node_id else { continue };
            let Some(sc) = sd.hosts.site_controllers.iter().find(|s| s.node_id == id) else {
                continue;
            };
            pair(
                &mut pairs,
                &format!("siteControllers[nodeId {id}].hostName"),
                &sc.host_name,
                &f,
                "siteControllerNodes[].hostName",
                node.host_name.as_deref(),
            );
            if let Some(mac) = &sc.p0_mac {
                pair(
                    &mut pairs,
                    &format!("siteControllers[nodeId {id}].p0Mac"),
                    mac.to_ascii_lowercase(),
                    &f,
                    "siteControllerNodes[].mac",
                    node.mac.as_deref().map(str::to_ascii_lowercase),
                );
            }
        }
    }

    let core = collaterals::core_values(ctx)?;
    files += 1;
    let f = core
        .path
        .file_name()
        .map(|x| x.to_string_lossy().into_owned())
        .unwrap_or_default();
    let t = &core.toml;
    pair(
        &mut pairs,
        "site.name",
        &sd.site.name,
        &f,
        "sitename",
        t.get("sitename").and_then(toml::Value::as_str),
    );
    pair(
        &mut pairs,
        "site.dnsZone",
        &sd.site.dns_zone,
        &f,
        "initial_domain_name",
        t.get("initial_domain_name").and_then(toml::Value::as_str),
    );
    // The URL handed to hosts on the static-assignments segment names the API by the same
    // external hostname.
    if let Some(url) = t.get("external_api_url").and_then(toml::Value::as_str) {
        let host = url
            .split_once("://")
            .map_or(url, |(_, rest)| rest)
            .split([':', '/'])
            .next()
            .unwrap_or_default();
        pair(
            &mut pairs,
            "site.apiHostname",
            &sd.site.api_hostname,
            &f,
            "external_api_url host",
            Some(host),
        );
    }
    // The API's external name sits beside the TOML in the Core values (`nico-api.hostname`,
    // or `hostname` in the subchart's own layout); the TLS SAN and the API URL come from it.
    let core_tree = &core.tree;
    let api = core_tree.root.get("nico-api").unwrap_or(&core_tree.root);
    pair(
        &mut pairs,
        "site.apiHostname",
        &sd.site.api_hostname,
        &f,
        "nico-api.hostname",
        api.get("hostname").and_then(serde_yaml::Value::as_str),
    );
    pair(
        &mut pairs,
        "network.datacenterAsn",
        n.datacenter_asn,
        &f,
        "datacenter_asn",
        t.get("datacenter_asn").and_then(toml::Value::as_integer),
    );
    // Every routing profile imports the site-controller target with one ASN; that is
    // the ASN the control-plane DPUs tag those routes with.
    if let (Some((cp_file, asn)), Some(rt)) = (
        &cp_routes_asn,
        n.fnn
            .as_ref()
            .and_then(|f| f.route_targets.get("siteController")),
    ) {
        let fnn = t.get("fnn");
        let mut profiles: Vec<&toml::Value> = fnn
            .and_then(|f| f.get("routing_profiles"))
            .and_then(toml::Value::as_table)
            .map(|p| p.values().collect())
            .unwrap_or_default();
        profiles.extend(
            fnn.and_then(|f| f.get("admin_vpc"))
                .and_then(|a| a.get("routing_profile")),
        );
        let mut asns: Vec<i64> = Vec::new();
        for import in profiles
            .iter()
            .filter_map(|p| p.get("route_target_imports"))
            .filter_map(toml::Value::as_array)
            .flatten()
        {
            if import.get("vni").and_then(toml::Value::as_integer) == Some(i64::from(*rt))
                && let Some(a) = import.get("asn").and_then(toml::Value::as_integer)
                && !asns.contains(&a)
            {
                asns.push(a);
            }
        }
        // Every distinct ASN the profiles import the target with is compared: two profiles
        // disagreeing with each other show up as one of them disagreeing with the yaml.
        for one in &asns {
            pair(
                &mut pairs,
                &format!("{cp_file} siteControllerRoutesAsn"),
                asn,
                &f,
                &format!("route_target_imports asn for vni {rt}"),
                Some(*one),
            );
        }
    }
    let seg_pairs = |pairs: &mut Vec<Pair>,
                     sd_key: &str,
                     prefix: IpNet,
                     gateway: Option<IpAddr>,
                     mtu: u32,
                     table: &str,
                     prefix_key: &str| {
        let Some(def) = t.get("networks").and_then(|x| x.get(table)) else {
            return;
        };
        pair(
            pairs,
            &format!("{sd_key}.prefix"),
            prefix,
            &f,
            &format!("[networks.{table}] {prefix_key}"),
            def.get(prefix_key).and_then(toml::Value::as_str),
        );
        if let Some(gateway) = gateway {
            pair(
                pairs,
                &format!("{sd_key}.gateway"),
                gateway,
                &f,
                &format!("[networks.{table}] gateway"),
                def.get("gateway").and_then(toml::Value::as_str),
            );
        }
        pair(
            pairs,
            &format!("{sd_key}.mtu"),
            mtu,
            &f,
            &format!("[networks.{table}] mtu"),
            def.get("mtu").and_then(toml::Value::as_integer),
        );
    };
    // The admin table is the one with `type = "admin"`, whatever its name; two of them
    // cannot both be the planned segment.
    let a = &n.segments.admin;
    let admin_tables: Vec<&String> = t
        .get("networks")
        .and_then(toml::Value::as_table)
        .map(|networks| {
            networks
                .iter()
                .filter(|(_, d)| d.get("type").and_then(toml::Value::as_str) == Some("admin"))
                .map(|(k, _)| k)
                .collect()
        })
        .unwrap_or_default();
    // Core allows several admin networks: the planned segment's table is the one whose
    // prefix matches, and a lone admin table is the planned one whatever its prefix (its
    // differences are the mismatches to report).
    // Either address family may be the planned one; the table's matching key is the one
    // compared, and the gateway only for IPv4, which Core keeps a gateway for.
    let prefix_key = |table: &str| {
        ["prefix", "prefix_v6"].into_iter().find(|k| {
            t.get("networks")
                .and_then(|x| x.get(table))
                .and_then(|d| d.get(k))
                .and_then(toml::Value::as_str)
                .and_then(|p| p.parse::<IpNet>().ok())
                == Some(a.prefix)
        })
    };
    let admin_table = admin_tables
        .iter()
        .find(|table| prefix_key(table).is_some())
        .or_else(|| (admin_tables.len() == 1).then(|| &admin_tables[0]));
    match admin_table {
        Some(table) => {
            // A lone table matched by no key is compared on the planned family's key, so
            // an IPv6 plan meets the table's `prefix_v6` (or its absence), not an absent
            // `prefix` that would drop the comparison.
            let key = prefix_key(table).unwrap_or(if matches!(a.prefix, IpNet::V6(_)) {
                "prefix_v6"
            } else {
                "prefix"
            });
            seg_pairs(
                &mut pairs,
                "network.segments.admin",
                a.prefix,
                (key == "prefix").then_some(a.gateway),
                a.mtu,
                table,
                key,
            )
        }
        // No admin table is `config.toml.rules`'s row.
        None if admin_tables.is_empty() => {}
        None => pair(
            &mut pairs,
            "network.segments.admin.prefix",
            a.prefix,
            &f,
            "[networks.*] type = \"admin\" prefix",
            Some(format!(
                "none of {} tables ({})",
                admin_tables.len(),
                admin_tables
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        ),
    }
    for seg in &n.segments.host_inband {
        // An IPv6 segment is the table's `prefix_v6`, as the reservation reader finds it;
        // Core keeps an IPv4 gateway beside it, which is not the planned IPv6 one.
        seg_pairs(
            &mut pairs,
            &format!("network.segments.hostInband[{}]", seg.name),
            seg.prefix,
            seg.prefix.addr().is_ipv4().then_some(seg.gateway),
            seg.mtu,
            &seg.name,
            if seg.prefix.addr().is_ipv6() {
                "prefix_v6"
            } else {
                "prefix"
            },
        );
    }
    if let Some(pool) = &n.pools.dpu_loopback {
        // Compared as the addresses handed out, not as written: a prefix and the range
        // covering the same addresses agree.
        let planned: Vec<(u32, u32)> = match (&pool.prefix, &pool.ranges) {
            (Some(IpNet::V4(p)), _) => vec![(u32::from(p.network()), u32::from(p.broadcast()))],
            (None, Some(ranges)) => ranges
                .iter()
                .filter_map(|r| match (r.start, r.end) {
                    (IpAddr::V4(a), IpAddr::V4(b)) => Some((u32::from(a), u32::from(b))),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        pair(
            &mut pairs,
            "network.pools.dpuLoopback",
            spans_text(&planned),
            &f,
            "[pools.lo-ip] addresses",
            pool_spans(t, "lo-ip").map(|s| spans_text(&s)),
        );
    }
    if let Some(tag) = &sd.versions.boot_artifacts {
        // Each boot-artifact image nico-pxe copies in, by the tag after its last `:`.
        let containers = core_tree
            .get("nico-pxe.bootArtifactContainers")
            .and_then(serde_yaml::Value::as_sequence)
            .into_iter()
            .flatten()
            .enumerate();
        for (i, c) in containers {
            let image = c.get("image").and_then(serde_yaml::Value::as_str);
            let got = image.and_then(|img| {
                let (_, after) = img.rsplit_once(':')?;
                (!after.contains('/')).then(|| after.to_string())
            });
            pair(
                &mut pairs,
                "versions.bootArtifacts",
                tag,
                &f,
                &format!("nico-pxe.bootArtifactContainers[{i}].image tag"),
                got,
            );
        }
    }
    for (sd_key, range, pool) in [
        ("network.pools.vlan", Some(n.pools.vlan), "vlan-id"),
        ("network.pools.vni", Some(n.pools.vni), "vni"),
        (
            "network.pools.externalVpcVni",
            n.pools.external_vpc_vni,
            "external-vpc-vni",
        ),
    ] {
        if let (Some(r), Some(ranges)) = (range, toml_ranges(t, pool)) {
            pair(
                &mut pairs,
                sd_key,
                format!("{}..{}", r.start, r.end),
                &f,
                &format!("[pools.{pool}] ranges"),
                Some(ranges),
            );
        }
    }
    if let (Some(fnn), Some(ranges)) = (&n.fnn, toml_ranges(t, "vpc-vni"))
        && !fnn.pools_vpc_vni.is_empty()
    {
        let sd_ranges: Vec<String> = fnn
            .pools_vpc_vni
            .iter()
            .map(|r| format!("{}..{}", r.start, r.end))
            .collect();
        pair(
            &mut pairs,
            "network.fnn.poolsVpcVni",
            sd_ranges.join(", "),
            &f,
            "[pools.vpc-vni] ranges",
            Some(ranges),
        );
    }
    if let Some(ranges) = toml_ranges(t, "fnn-asn") {
        // The per-DPU pool is the range less what the layout reserves, as the pools check
        // derives it; rendered as its contiguous runs.
        let range = n.bgp_asn_start..=n.bgp_asn_end;
        let mut reserved: Vec<u32> = vec![n.site_controller_routes_asn()];
        reserved.extend(
            sd.hosts
                .site_controllers
                .iter()
                .map(|c| n.site_controller_asn(c.node_id)),
        );
        reserved.retain(|a| range.contains(a));
        reserved.sort_unstable();
        reserved.dedup();
        // A wider cursor, so a range ending at the largest ASN keeps its last value.
        let mut runs: Vec<String> = Vec::new();
        let mut start = u64::from(n.bgp_asn_start);
        let end_marker = u64::from(n.bgp_asn_end) + 1;
        for r in reserved
            .iter()
            .map(|&r| u64::from(r))
            .chain(std::iter::once(end_marker))
        {
            if r > start {
                runs.push(format!("{start}..{}", r - 1));
            }
            start = r + 1;
        }
        pair(
            &mut pairs,
            "the per-DPU ASN pool (the range less the routes and site-controller ASNs)",
            runs.join(", "),
            &f,
            "[pools.fnn-asn] ranges",
            Some(ranges),
        );
    }
    if let Some(fnn) = &n.fnn {
        // The pool may be the planned prefix less the controllers' addresses: a prefix
        // inside the plan is held to those by the pools row and the overlap matrix, not
        // compared here.
        let core_vpc = collaterals::toml_str(t, "pools.vpc-dpu-lo.prefix");
        let inside = core_vpc
            .and_then(|p| p.parse::<IpNet>().ok())
            .is_some_and(|p| {
                p != fnn.vpc_vrf_loopback_prefix && fnn.vpc_vrf_loopback_prefix.contains(&p)
            });
        if !inside {
            pair(
                &mut pairs,
                "network.fnn.vpcVrfLoopbackPrefix",
                fnn.vpc_vrf_loopback_prefix,
                &f,
                "[pools.vpc-dpu-lo] prefix",
                core_vpc,
            );
        }
        if let Some(v) = fnn.admin_vpc_vni {
            pair(
                &mut pairs,
                "network.fnn.adminVpcVni",
                v,
                &f,
                "[fnn.admin_vpc] vpc_vni",
                t.get("fnn")
                    .and_then(|x| x.get("admin_vpc"))
                    .and_then(|x| x.get("vpc_vni"))
                    .and_then(toml::Value::as_integer),
            );
        }
    }
    let list = |key: &str| -> Option<String> {
        let items = t.get(key)?.as_array()?;
        Some(
            items
                .iter()
                .filter_map(toml::Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
        )
    };
    pair(
        &mut pairs,
        "network.ntpServers",
        n.ntp_servers
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        &f,
        "ntp_servers",
        list("ntp_servers"),
    );
    pair(
        &mut pairs,
        "network.forgeOverlayPrefixes",
        n.forge_overlay_prefixes
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        &f,
        "site_fabric_prefixes",
        list("site_fabric_prefixes"),
    );
    let v = &n.service_vips;
    pair(
        &mut pairs,
        "network.serviceVips.dhcp",
        v.dhcp,
        &f,
        "dhcp_servers",
        list("dhcp_servers"),
    );
    // Each VIP against its Service's loadBalancerIPs annotation in the Core values.
    let lb = |path: &str| -> Option<String> {
        let ips: Vec<String> = core
            .vips
            .iter()
            .filter(|(k, _)| k == path || k.starts_with(&format!("{path}[")))
            .map(|(_, ip)| ip.to_string())
            .collect();
        (!ips.is_empty()).then(|| ips.join(", "))
    };
    for (key, ip, path) in [
        ("api", Some(v.api), "nico-api.externalService"),
        ("dhcp", Some(v.dhcp), "nico-dhcp.externalService"),
        ("dhcpV6", v.dhcp_v6, "nico-dhcp.v6ExternalService"),
        ("pxe", Some(v.pxe), "nico-pxe.externalService"),
        (
            "sshConsole",
            Some(v.ssh_console),
            "nico-ssh-console-rs.externalService",
        ),
        ("unbound", v.unbound, "unbound.externalService"),
    ] {
        if let Some(ip) = ip {
            pair(
                &mut pairs,
                &format!("network.serviceVips.{key}"),
                ip,
                &f,
                path,
                lb(path),
            );
        }
    }
    // Per pod, by position: pod i takes annotation i, so a swapped pair is two mismatches,
    // not one equal set.
    for (key, ips, svc) in [("dns", &v.dns, "nico-dns"), ("ntp", &v.ntp, "nico-ntp")] {
        let path = format!("{svc}.externalService.perPodAnnotations");
        // Placed by the entry's index, so an empty entry stays an absence at its position.
        // Every address of an entry (a dual-stack pin has two) is compared, not the last.
        // One slot per entry of the sequence itself, so a key that merely looks like an
        // index is not one.
        let entries = core
            .tree
            .get(&path)
            .and_then(serde_yaml::Value::as_sequence)
            .map_or(0, Vec::len);
        let got: Vec<Option<Vec<String>>> = (0..entries)
            .map(|i| {
                let at = format!("{path}[{i}]");
                let ips: Vec<String> = core
                    .vips
                    .iter()
                    .filter(|(k, _)| *k == at)
                    .map(|(_, ip)| ip.to_string())
                    .collect();
                (!ips.is_empty()).then_some(ips)
            })
            .collect();
        // Nothing to compare only when neither file lists a VIP; a definition listing VIPs
        // the values pin nowhere is a mismatch at every index.
        if got.is_empty() && ips.is_empty() {
            continue;
        }
        for i in 0..ips.len().max(got.len()) {
            pair(
                &mut pairs,
                &format!("network.serviceVips.{key}[{i}]"),
                ips.get(i)
                    .map_or("(absent)".to_string(), ToString::to_string),
                &f,
                &format!("{path}[{i}]"),
                Some(
                    got.get(i)
                        .and_then(Option::as_ref)
                        .map_or("(absent)".to_string(), |g| g.join(", ")),
                ),
            );
        }
    }

    let hv = collaterals::helm_prereqs_values(ctx)?;
    files += 1;
    pair(
        &mut pairs,
        "site.name",
        &sd.site.name,
        &hv.name(),
        "siteName",
        hv.str("siteName"),
    );

    let mismatches: Vec<String> = pairs
        .iter()
        .filter(|p| canonical(&p.site_def) != canonical(&p.collateral))
        .map(|p| {
            format!(
                "{} {} vs {} {} {}",
                p.key, p.site_def, p.file, p.file_key, p.collateral
            )
        })
        .collect();
    if mismatches.is_empty() {
        Ok(Outcome::Pass(format!(
            "{} keys compared across {files} files, all equal",
            pairs.len()
        )))
    } else {
        Ok(Outcome::Fail {
            observed: mismatches.join("; "),
            fix: "pick one as the source and copy the value to the other".to_string(),
        })
    }
}

/// MACs the sample ships with, which a provider forgets to replace.
const PLACEHOLDER_MACS: [&str; 2] = ["aa:aa:aa:aa:aa:aa", "00:00:00:00:00:00"];

/// The control-plane DPU site yaml against the rules `build-dpu-install-iso.sh` enforces,
/// re-expressed here so the provider learns of them before the build.
fn cp_dpu_rules(ctx: &Ctx) -> eyre::Result<Outcome> {
    if ctx.decided("dpu-in-the-site-controllers", "no DPU") {
        return Ok(Outcome::Skip(
            "the site controllers carry no DPU; no ISO is built".to_string(),
        ));
    }
    let cp = match collaterals::cp_dpu_site_yaml(ctx) {
        Ok(Some(cp)) => cp,
        Ok(None) => {
            return Ok(Outcome::Fail {
                observed: "collaterals.cpDpuSiteYaml not named".to_string(),
                fix: "name the scripts/control-plane-dpu site yaml under collaterals".to_string(),
            });
        }
        Err(e) => {
            // deny_unknown_fields: the builder's "Unsupported field in site config".
            return Ok(Outcome::Fail {
                observed: format!("{e:#}"),
                fix: "use only the keys scripts/control-plane-dpu/site-sample.yaml shows"
                    .to_string(),
            });
        }
    };
    let name = cp
        .path
        .file_name()
        .map(|x| x.to_string_lossy().into_owned())
        .unwrap_or_default();
    let c = &cp.site;
    let mut problems: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let missing = |problems: &mut Vec<String>, present: bool, field: &str| {
        if !present {
            problems.push(format!("'{field}' is required"));
        }
    };
    missing(&mut problems, c.bgp_asn_start.is_some(), "bgpAsnStart");
    // The builder's ASN rule, `must be a valid ASN (1-4294967295)`: the type bounds the
    // top, so zero is the value left to refuse, in whichever ASN field states it.
    let asn = |problems: &mut Vec<String>, value: Option<u32>, field: &str| {
        if value == Some(0) {
            problems.push(format!(
                "'{field}' must be a valid ASN (1-4294967295), got: 0"
            ));
        }
    };
    asn(&mut problems, c.bgp_asn_start, "bgpAsnStart");
    asn(&mut problems, c.datacenter_asn, "datacenterAsn");
    asn(
        &mut problems,
        c.site_controller_routes_asn,
        "siteControllerRoutesAsn",
    );
    missing(
        &mut problems,
        c.forge_dpu_loopback_prefix.is_some(),
        "forgeDpuLoopbackPrefix",
    );
    missing(
        &mut problems,
        c.forge_control_plane_prefix.is_some(),
        "forgeControlPlanePrefix",
    );
    missing(
        &mut problems,
        c.forge_service_vip_prefix.is_some(),
        "forgeServiceVipPrefix",
    );
    missing(
        &mut problems,
        c.site_controller_mtu_size.is_some(),
        "siteControllerMtuSize",
    );
    missing(&mut problems, c.name_server.is_some(), "nameServer");
    // `require_field` in the builder: an empty value is a missing one.
    missing(
        &mut problems,
        c.ubuntu_password_hash
            .as_deref()
            .is_some_and(|h| !h.is_empty()),
        "ubuntuPasswordHash",
    );

    let nodes = c.site_controller_nodes.len() as u64;
    if nodes == 0 {
        problems.push("siteControllerNodes is empty".to_string());
    }
    let mut ids: Vec<u32> = c
        .site_controller_nodes
        .iter()
        .filter_map(|x| x.node_id)
        .collect();
    ids.sort_unstable();
    let expected_ids: Vec<u32> = (1..=nodes as u32).collect();
    if ids != expected_ids {
        problems.push(format!(
            "siteControllerNodes: nodeId values must be unique integers from 1 to {nodes}, got: {}",
            ids.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    let mut host_names: Vec<&str> = Vec::new();
    for (i, node) in c.site_controller_nodes.iter().enumerate() {
        let who = node
            .host_name
            .clone()
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| format!("siteControllerNodes[{i}]"));
        // As the builder: an empty name is a missing one, and a name is used once.
        match node.host_name.as_deref() {
            None | Some("") => {
                problems.push(format!("siteControllerNodes[{i}]: hostName is required"));
            }
            Some(h) if host_names.contains(&h) => {
                problems.push(format!(
                    "siteControllerNodes[{i}]: hostName '{h}' is not unique"
                ));
            }
            Some(h) => host_names.push(h),
        }
        match node.mac.as_deref() {
            None => problems.push(format!("{who}: mac is required")),
            Some(m) if m.parse::<mac_address::MacAddress>().is_err() => {
                problems.push(format!("{who}: mac '{m}' is not a valid MAC address"));
            }
            Some(m) if PLACEHOLDER_MACS.contains(&m.to_ascii_lowercase().as_str()) => {
                warnings.push(format!("{who}: mac {m} is the sample's placeholder"));
            }
            Some(_) => {}
        }
    }
    // `validate_cidr` and `validate_ip` in the builder take IPv4 only.
    for (key, p) in [
        ("forgeDpuLoopbackPrefix", c.forge_dpu_loopback_prefix),
        ("forgeControlPlanePrefix", c.forge_control_plane_prefix),
        ("forgeServiceVipPrefix", c.forge_service_vip_prefix),
        (
            "fnn.vpcVrfLoopbackPrefix",
            c.fnn.as_ref().and_then(|f| f.vpc_vrf_loopback_prefix),
        ),
    ] {
        if let Some(IpNet::V6(p)) = p {
            problems.push(format!(
                "{key} {p} is IPv6; the ISO builder takes IPv4 prefixes only"
            ));
        }
    }
    if let Some(ip) = c.name_server
        && ip.is_ipv6()
    {
        problems.push(format!(
            "nameServer {ip} is IPv6; the ISO builder takes an IPv4 address"
        ));
    }
    if let Some(p) = c.forge_dpu_loopback_prefix
        && addresses(&p) <= nodes
    {
        problems.push(format!(
            "forgeDpuLoopbackPrefix {p} is too small for {nodes} node(s) (capacity {} addresses, need > {nodes})",
            addresses(&p)
        ));
    }
    if let Some(p) = c.forge_control_plane_prefix
        && addresses(&p) < nodes * 2
    {
        problems.push(format!(
            "forgeControlPlanePrefix {p} is too small for {nodes} node(s) (capacity {} addresses, need >= {})",
            addresses(&p),
            nodes * 2
        ));
    }
    if let Some(v) = &c.install_with_leaf_password
        && v.as_bool().is_none()
    {
        problems.push(format!(
            "'installWithLeafPassword' must be true or false, got: {}",
            serde_yaml::to_string(v).unwrap_or_default().trim()
        ));
    }

    match ctx.decision("smn") {
        Some(_) if ctx.decided("smn", "SMN on the control-plane DPU") && c.fnn.is_none() => {
            problems.push(
                "smn is SMN on the control-plane DPU but the site yaml has no fnn block"
                    .to_string(),
            );
        }
        Some(_) if !ctx.decided("smn", "SMN on the control-plane DPU") && c.fnn.is_some() => {
            problems.push(
                "the site yaml has an fnn block but smn is not SMN on the control-plane DPU"
                    .to_string(),
            );
        }
        _ => {}
    }
    if let Some(fnn) = &c.fnn {
        missing(
            &mut problems,
            c.site_controller_routes_asn.is_some(),
            "siteControllerRoutesAsn",
        );
        missing(&mut problems, c.datacenter_asn.is_some(), "datacenterAsn");
        missing(
            &mut problems,
            fnn.control_plane_vni.is_some(),
            "fnn.controlPlaneVni",
        );
        missing(
            &mut problems,
            fnn.common_managed_node_bmc_route_target.is_some(),
            "fnn.commonManagedNodeBmcRouteTarget",
        );
        missing(
            &mut problems,
            fnn.common_site_controller_route_target.is_some(),
            "fnn.commonSiteControllerRouteTarget",
        );
        missing(
            &mut problems,
            fnn.common_admin_network_target.is_some(),
            "fnn.commonAdminNetworkTarget",
        );
        missing(
            &mut problems,
            fnn.vpc_vrf_loopback_prefix.is_some(),
            "fnn.vpcVrfLoopbackPrefix",
        );
        if let Some(p) = fnn.vpc_vrf_loopback_prefix
            && addresses(&p) < nodes
        {
            problems.push(format!(
                "fnn.vpcVrfLoopbackPrefix {p} is too small for {nodes} node(s) (capacity {} addresses, need >= {nodes})",
                addresses(&p)
            ));
        }
        if let Some(rt) = &fnn.route_targets_to_import {
            match rt.as_mapping() {
                None => problems.push(
                    "'fnn.routeTargetsToImport' must be a map whose keys are full numeric route targets ('<asn>:<n>: {}' per entry), not a sequence".to_string(),
                ),
                Some(map) => {
                    let canonical = |s: &str| s == "0" || (!s.starts_with('0') && !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
                    let fixed: Vec<String> = [
                        fnn.common_managed_node_bmc_route_target,
                        fnn.common_admin_network_target,
                        fnn.common_site_controller_route_target,
                    ]
                    .into_iter()
                    .flatten()
                    .filter_map(|n| c.datacenter_asn.map(|a| format!("{a}:{n}")))
                    .collect();
                    for k in map.keys() {
                        let key = k.as_str().map(str::to_string).unwrap_or_else(|| serde_yaml::to_string(k).unwrap_or_default().trim().to_string());
                        let ok = key.split_once(':').is_some_and(|(a, b)| canonical(a) && canonical(b));
                        if !ok {
                            problems.push(format!("'fnn.routeTargetsToImport': key '{key}' is not a full numeric route target <asn>:<n> (decimal, no leading zeros)"));
                        } else if fixed.contains(&key) {
                            problems.push(format!("'fnn.routeTargetsToImport': key '{key}' duplicates a fixed import the template already renders"));
                        }
                    }
                }
            }
        }
    }

    if !problems.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{name}: {}", problems.join("; ")),
            fix: "edit the field named; build-dpu-install-iso.sh enforces the same rule"
                .to_string(),
        });
    }
    if !warnings.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{name}: {}", warnings.join("; ")),
            fix: "replace the placeholder with the DPU's p0 MAC".to_string(),
        });
    }
    Ok(Outcome::Pass(format!(
        "{name}: {nodes} nodes{}, builder rules hold",
        if c.fnn.is_some() { ", fnn" } else { "" }
    )))
}

#[cfg(test)]
mod collateral_tests {
    use super::*;
    use crate::fixture::{Example, observed};

    const CORE: &str = "helm-prereqs/values/nico-core.yaml";
    const PREREQS: &str = "helm-prereqs/values.yaml";
    const CP_DPU: &str = "control-plane-dpu/site.yaml";
    const SC3: &str = "    - { hostName: sc3, hostSerial: ABC1233, model: Dell R760, nodeId: 3, bmc: 10.10.248.51, dpuBmc: 10.10.248.54, p0Mac: \"aa:bb:cc:dd:ee:03\",\n        dpuSsh: { address: 10.10.248.57, user: ubuntu },\n        uplinks: [{ port: p0, tor: dc1-tor-01, torPort: Ethernet1/3 }, { port: p1, tor: dc1-tor-02, torPort: Ethernet1/3 }] }\n";

    struct Case {
        name: &'static str,
        splices: &'static [(&'static str, &'static str, &'static str)],
        want: fn(&Outcome) -> bool,
        /// Every entry has to appear in the observed text.
        observed_has: &'static [&'static str],
    }

    fn run_cases(check: fn(&Ctx) -> eyre::Result<Outcome>, cases: &[Case]) {
        for c in cases {
            let ex = Example::new();
            for (file, from, to) in c.splices {
                ex.splice(file, from, to);
            }
            let o = ex.run(check);
            assert!((c.want)(&o), "{}: got {o:?}", c.name);
            let obs = observed(&o);
            for want in c.observed_has {
                assert!(
                    obs.contains(want),
                    "{}: observed `{obs}` lacks `{want}`",
                    c.name
                );
            }
        }
    }

    #[test]
    fn site_controller_outcomes() {
        run_cases(
            site_controllers,
            &[
                Case {
                    name: "the example passes, naming the placeholder table in the observed text",
                    splices: &[],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &[
                        "3 controllers; postgres 3 instances, 50Gi, 8Gi, 1000 (nico-api default) connections for 128 hosts; sizing table from helm-prereqs/values.yaml",
                    ],
                },
                Case {
                    name: "two controllers fail, the fix naming the controller alone",
                    splices: &[("site-def.yaml", SC3, "")],
                    want: |o| matches!(o, Outcome::Fail { fix, .. } if fix == "add a site controller"),
                    observed_has: &["2 site controllers, three are required"],
                },
                Case {
                    name: "one instance with the chart's synchronous default blocks writes and fails, the fix naming both keys",
                    splices: &[(
                        PREREQS,
                        "  instances: 3\n  synchronousMode: true\n",
                        "  instances: 1\n",
                    )],
                    want: |o| {
                        matches!(o, Outcome::Fail { fix, .. }
                            if fix == "set postgresql.instances to 3, or synchronousMode: false for a development site")
                    },
                    observed_has: &[
                        "postgresql.instances 1 with synchronousMode absent (the chart defaults it to true) blocks every write",
                    ],
                },
                Case {
                    name: "one instance with synchronous mode off is the development warning",
                    splices: &[(
                        PREREQS,
                        "  instances: 3\n  synchronousMode: true\n",
                        "  instances: 1\n  synchronousMode: false\n",
                    )],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &["postgresql.instances 1: one instance is for development"],
                },
                Case {
                    name: "two instances warn with their own remedy, not the sizing one",
                    splices: &[(PREREQS, "  instances: 3\n", "  instances: 2\n")],
                    want: |o| {
                        matches!(o, Outcome::Warn { fix, .. }
                            if fix == "set postgresql.instances to 3 so a replica outlives one failure")
                    },
                    observed_has: &[
                        "postgresql.instances 2: one failure leaves a lone instance with no replica",
                    ],
                },
                Case {
                    name: "zero instances deploys no Postgres and fails",
                    splices: &[(
                        PREREQS,
                        "  instances: 3\n  synchronousMode: true\n",
                        "  instances: 0\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["postgresql.instances 0 deploys no Postgres instance"],
                },
                Case {
                    name: "an instance count that is not a number fails instead of passing unread",
                    splices: &[(
                        PREREQS,
                        "  instances: 3\n  synchronousMode: true\n",
                        "  instances: three\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["postgresql.instances three is not a non-negative integer"],
                },
                Case {
                    name: "a memory limit below the table's row warns naming both sizes",
                    splices: &[(PREREQS, "memory: \"8Gi\"", "memory: \"2Gi\"")],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &[
                        "postgresql.resources.limits.memory 2Gi below the 4Gi the table gives 128 hosts",
                    ],
                },
                Case {
                    name: "a volume size is read for its shape but not judged, the table having no column for it",
                    splices: &[(PREREQS, "volumeSize: \"50Gi\"", "volumeSize: \"1Gi\"")],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["1Gi"],
                },
                Case {
                    name: "a host count beyond the table's last row warns, the fix asking for a table that covers it",
                    splices: &[(
                        "site-def.yaml",
                        "counts: { hosts: 128, dpus: 128,",
                        "counts: { hosts: 6000, dpus: 128,",
                    )],
                    want: |o| {
                        matches!(o, Outcome::Warn { fix, .. }
                            if fix.contains("give --sizing-table a table whose last row covers 6000 hosts"))
                    },
                    observed_has: &[
                        "6000 hosts is beyond the sizing table's last row (5000 hosts)",
                    ],
                },
                Case {
                    name: "a quantity the row cannot read fails beyond the table's last row too",
                    splices: &[
                        (
                            "site-def.yaml",
                            "counts: { hosts: 128, dpus: 128,",
                            "counts: { hosts: 6000, dpus: 128,",
                        ),
                        (PREREQS, "volumeSize: \"50Gi\"", "volumeSize: \"50%\""),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["postgresql.volumeSize 50% is not a quantity this row reads"],
                },
                Case {
                    name: "a size that is neither a string nor a byte count fails naming the key",
                    splices: &[(PREREQS, "memory: \"8Gi\"", "memory: false")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "postgresql.resources.limits.memory is neither a size nor a byte count",
                    ],
                },
                Case {
                    name: "a connection limit that is not a count fails naming it",
                    // A top-level key has to precede the first table.
                    splices: &[(
                        CORE,
                        "      sitename = \"site1\"\n",
                        "      sitename = \"site1\"\n      max_database_connections = \"5000\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "max_database_connections \"5000\" is not a non-negative integer",
                    ],
                },
                Case {
                    name: "connections above the chart's cap fail even beyond the table's last row",
                    splices: &[
                        (
                            "site-def.yaml",
                            "counts: { hosts: 128, dpus: 128,",
                            "counts: { hosts: 6000, dpus: 128,",
                        ),
                        (
                            CORE,
                            "      sitename = \"site1\"\n",
                            "      sitename = \"site1\"\n      max_database_connections = 2048\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["max_database_connections 2048 above the 1024"],
                },
                Case {
                    name: "a memory limit given as a byte count is read",
                    splices: &[(PREREQS, "memory: \"8Gi\"", "memory: 8589934592")],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["8589934592"],
                },
                Case {
                    name: "a fractional memory limit is read, not skipped",
                    splices: &[(PREREQS, "memory: \"8Gi\"", "memory: \"1.5Gi\"")],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &["postgresql.resources.limits.memory 1.5Gi below the"],
                },
                Case {
                    name: "a quantity in a form the row does not read is named",
                    splices: &[(PREREQS, "memory: \"8Gi\"", "memory: \"50%\"")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "postgresql.resources.limits.memory 50% is not a quantity this row reads",
                    ],
                },
                Case {
                    name: "postgresql.enabled false reads as external Postgres when nothing pins it",
                    splices: &[
                        (
                            PREREQS,
                            "postgresql:\n  enabled: true\n",
                            "postgresql:\n  enabled: false\n",
                        ),
                        (PREREQS, "volumeSize: \"50Gi\"", "volumeSize: \"1Gi\""),
                    ],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["Postgres rows skipped: External Postgres"],
                },
                Case {
                    name: "external Postgres skips the Postgres rows only",
                    splices: &[
                        (
                            "site-def.yaml",
                            "  build-host: Yes\n",
                            "  build-host: Yes\n  core-postgres: External Postgres\n",
                        ),
                        (PREREQS, "volumeSize: \"50Gi\"", "volumeSize: \"1Gi\""),
                    ],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["3 controllers; Postgres rows skipped: External Postgres"],
                },
            ],
        );
    }

    #[test]
    fn prefix_outcomes() {
        run_cases(
            prefixes,
            &[
                Case {
                    name: "a Core network equal to the pod CIDR is an overlap, not one prefix",
                    splices: &[(
                        CORE,
                        "      reserve_first = 2\n",
                        "      reserve_first = 2\n\n      [networks.dup]\n      type = \"underlay\"\n      prefix = \"10.233.64.0/18\"\n      gateway = \"10.233.64.1\"\n      reserve_first = 1\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[networks.dup] 10.233.64.0/18 (nico-core.yaml) overlaps kubernetes.podCidr 10.233.64.0/18 (site-def.yaml)",
                    ],
                },
                Case {
                    name: "the consistent set passes",
                    splices: &[],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["prefixes from 4 files"],
                },
                Case {
                    name: "a TOML segment shifted into another's range fails naming both",
                    splices: &[(
                        CORE,
                        "prefix = \"10.10.72.0/23\"",
                        "prefix = \"10.10.60.0/23\"",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[networks.admin] 10.10.60.0/24 (nico-core.yaml) overlaps [networks.rack1] 10.10.60.0/23 (nico-core.yaml)",
                    ],
                },
                Case {
                    name: "a gateway outside its prefix fails",
                    splices: &[(CORE, "gateway = \"10.10.60.1\"", "gateway = \"10.10.61.1\"")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["[networks.admin] gateway 10.10.61.1 outside 10.10.60.0/24"],
                },
                Case {
                    name: "a prefix repeated in the TOML is caught when another file states it too",
                    splices: &[
                        (
                            CORE,
                            "prefix = \"10.10.60.0/24\"",
                            "prefix = \"10.10.63.128/26\"",
                        ),
                        (
                            CORE,
                            "prefix = \"10.10.72.0/23\"",
                            "prefix = \"10.10.63.128/26\"",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[networks.rack1] 10.10.63.128/26 (nico-core.yaml) duplicates [networks.admin] in the same file",
                    ],
                },
                Case {
                    name: "a secondary IPv6 prefix joins the matrix",
                    splices: &[
                        (
                            CORE,
                            "prefix = \"10.10.60.0/24\"",
                            "prefix = \"10.10.60.0/24\"\n      prefix_v6 = \"fd00:1::/64\"",
                        ),
                        (
                            CORE,
                            "prefix = \"10.10.72.0/23\"",
                            "prefix = \"10.10.72.0/23\"\n      prefix_v6 = \"fd00:1::/64\"",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[networks.rack1] prefix_v6 fd00:1::/64 (nico-core.yaml) duplicates [networks.admin] prefix_v6 in the same file",
                    ],
                },
                Case {
                    name: "a gateway that is not an address fails naming it",
                    splices: &[(CORE, "gateway = \"10.10.60.1\"", "gateway = \"not-an-ip\"")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[networks.admin] gateway not-an-ip in nico-core.yaml is not an address",
                    ],
                },
                Case {
                    name: "a misaligned prefix in the site yaml fails",
                    splices: &[(
                        CP_DPU,
                        "forgeDpuLoopbackPrefix: 10.10.63.128/26",
                        "forgeDpuLoopbackPrefix: 10.10.63.130/26",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "forgeDpuLoopbackPrefix 10.10.63.130/26 (site.yaml) is not aligned",
                    ],
                },
            ],
        );
    }

    /// The VPC DPU loopback pool is sized only when the TOML turns the feature on, and
    /// then as a floor: a shortfall warns and asks for a much larger prefix.
    /// Kubernetes quantities: binary and decimal suffixes, a decimal exponent and bytes;
    /// a percentage is not a size.
    #[test]
    fn quantities_are_read_in_every_kubernetes_form() {
        const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
        assert_eq!(quantity_gi("8Gi"), Some(8.0));
        assert_eq!(quantity_gi("+8Gi"), Some(8.0));
        assert_eq!(quantity_gi("++8Gi"), None);
        assert_eq!(quantity_gi("-8Gi"), None);
        assert_eq!(quantity_gi("1Pi"), Some(1024.0 * 1024.0));
        assert!((quantity_gi("8589934592000m").unwrap() - 8.0).abs() < 1e-9);
        assert_eq!(quantity_gi("8E"), Some(8e18 / GIB));
        assert_eq!(quantity_gi("8e9"), Some(8e9 / GIB));
        assert_eq!(quantity_gi("8E9"), Some(8e9 / GIB));
        assert_eq!(quantity_gi("1073741824"), Some(1.0));
        assert_eq!(quantity_gi("50%"), None);
        assert_eq!(quantity_gi("8e"), None);
    }

    #[test]
    fn vpc_dpu_loopback_pool_outcomes() {
        const FLAG_ON: (&str, &str, &str) = (
            CORE,
            "      [fnn.admin_vpc]\n      enabled = true\n",
            "      [fnn]\n      use_vpc_vrf_loopback = true\n\n      [fnn.admin_vpc]\n      enabled = true\n",
        );
        run_cases(
            pools,
            &[
                Case {
                    name: "with the feature off the pool is reported unused",
                    splices: &[],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &[
                        "VPC DPU loopbacks: pool unused (fnn.use_vpc_vrf_loopback off)",
                    ],
                },
                Case {
                    name: "with the feature on the pool is sized against the DPUs",
                    splices: &[FLAG_ON],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &[
                        "VPC DPU loopbacks: 253 for 128 dpus (a floor: one per DPU and VPC)",
                    ],
                },
                Case {
                    name: "a pool below one per DPU warns and asks for a /16",
                    splices: &[
                        FLAG_ON,
                        (CORE, "end = \"10.10.255.255\"", "end = \"10.10.255.66\""),
                    ],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &["VPC DPU loopbacks: 64 for 128 dpus"],
                },
                Case {
                    name: "an IPv6 prefix in the IPv4 loopback pool fails, not read as absent",
                    splices: &[(
                        CORE,
                        "prefix = \"10.10.62.0/24\"",
                        "prefix = \"fd00:62::/120\"",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["[pools.lo-ip] prefix fd00:62::/120 is not an IPv4 prefix"],
                },
                Case {
                    name: "a pool handing out a control-plane DPU's VPC loopback fails",
                    splices: &[
                        FLAG_ON,
                        (CORE, "start = \"10.10.255.3\"", "start = \"10.10.255.2\""),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[pools.vpc-dpu-lo] hands out 10.10.255.2, control-plane DPU VPC loopbacks in network.fnn.vpcVrfLoopbackPrefix 10.10.255.0/24",
                    ],
                },
            ],
        );
    }

    /// setup.sh refuses to install Core from explicit values whose `[dpf]` block does not
    /// read `enabled = true` to its own text scan while it installs DPF.
    #[test]
    fn setup_command_dpf_values_outcomes() {
        run_cases(
            setup_command,
            &[
                Case {
                    name: "installing DPF and Core from values whose [dpf] block is not enabled fails",
                    splices: &[(
                        CORE,
                        "      [dpf]\n      enabled = true\n",
                        "      [dpf]\n      enabled = false\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["reads the [dpf] table's enabled as false"],
                },
                Case {
                    name: "a [dpf] header with a trailing comment is no header to setup.sh's scan",
                    splices: &[(
                        CORE,
                        "      [dpf]\n      enabled = true\n",
                        "      [dpf]   # site DPF settings\n      enabled = true\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["reads the [dpf] table's enabled as absent"],
                },
                Case {
                    name: "a [dpf] block in the global TOML is the first one setup.sh's scan reads",
                    splices: &[(
                        CORE,
                        "  siteConfig:\n    enabled: true\n",
                        "  configFiles:\n    nicoApiConfig: |\n      [dpf]\n      enabled = false\n  siteConfig:\n    enabled: true\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["reads the [dpf] table's enabled as false"],
                },
            ],
        );
    }

    /// An unverified default file is remedied by naming the file, not by the DPF remedy.
    #[test]
    fn an_unverified_default_file_gets_a_path_remedy() {
        let ex = crate::fixture::Example::new();
        ex.splice(
            "site-def.yaml",
            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
            "command: ./setup.sh -y --metallb-config values/metallb-config.yaml --skip-rms",
        );
        match ex.run(setup_command) {
            Outcome::Warn { observed, fix } => {
                assert!(observed.contains("not verified"), "{observed}");
                assert!(fix.contains("name the values file by a path"), "{fix}");
                assert!(!fix.contains("install DPF"), "{fix}");
            }
            o => panic!("expected a warning: {o:?}"),
        }
    }

    /// setup.sh reads a relative operand from its own directory: with the script named by an
    /// absolute path the operand names one file, compared by identity; one not present here
    /// is reported unverified, not matched by its trailing components.
    #[test]
    fn a_relative_operand_is_read_from_an_absolute_scripts_directory() {
        let ex = crate::fixture::Example::new();
        let script = ex.path("helm-prereqs/setup.sh");
        ex.splice(
            "site-def.yaml",
            "command: ./setup.sh -y",
            &format!("command: {} -y", script.display()),
        );
        let o = ex.run(setup_command);
        assert!(matches!(o, Outcome::Pass(_)), "{o:?}");
        std::fs::copy(
            ex.path("helm-prereqs/values/nico-core.yaml"),
            ex.path("helm-prereqs/values/other-core.yaml"),
        )
        .unwrap();
        ex.splice(
            "site-def.yaml",
            "--core-values values/nico-core.yaml",
            "--core-values values/other-core.yaml",
        );
        let o = ex.run(setup_command);
        assert!(
            matches!(o, Outcome::Fail { .. })
                && crate::fixture::observed(&o)
                    .contains("values/other-core.yaml is not the collateral"),
            "{o:?}"
        );
        ex.splice(
            "site-def.yaml",
            "--core-values values/other-core.yaml",
            "--core-values values/missing.yaml",
        );
        let o = ex.run(setup_command);
        assert!(
            matches!(o, Outcome::Warn { .. })
                && crate::fixture::observed(&o)
                    .contains("values/missing.yaml names a file that is not present here"),
            "{o:?}"
        );
    }

    /// With setup.sh named by an absolute path, the file it reads without `--core-values` is
    /// known: the collateral passes when it is that file and fails when it is another.
    #[test]
    fn omitted_core_values_are_compared_by_identity_with_an_absolute_setup_sh() {
        let ex = crate::fixture::Example::new();
        let script = ex.path("helm-prereqs/setup.sh");
        ex.splice(
            "site-def.yaml",
            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
            &format!(
                "command: {} -y --metallb-config values/metallb-config.yaml --skip-rms",
                script.display()
            ),
        );
        assert!(
            matches!(ex.run(setup_command), Outcome::Pass(_)),
            "{:?}",
            ex.run(setup_command)
        );
        std::fs::copy(
            ex.path("helm-prereqs/values/nico-core.yaml"),
            ex.path("helm-prereqs/values/other-core.yaml"),
        )
        .unwrap();
        ex.splice(
            "site-def.yaml",
            "coreValues: ./helm-prereqs/values/nico-core.yaml",
            "coreValues: ./helm-prereqs/values/other-core.yaml",
        );
        let o = ex.run(setup_command);
        assert!(matches!(o, Outcome::Fail { .. }), "{o:?}");
        assert!(
            crate::fixture::observed(&o).contains("which is not the collateral"),
            "{o:?}"
        );
        // A guard naming a script in another directory does not choose the defaults: the
        // invocation's directory does, and its values file is not here.
        ex.splice(
            "site-def.yaml",
            &format!(
                "command: {} -y --metallb-config values/metallb-config.yaml --skip-rms",
                script.display()
            ),
            &format!(
                "command: test -x {} && /opt/elsewhere/setup.sh -y --metallb-config values/metallb-config.yaml --skip-rms",
                script.display()
            ),
        );
        ex.splice(
            "site-def.yaml",
            "coreValues: ./helm-prereqs/values/other-core.yaml",
            "coreValues: ./helm-prereqs/values/nico-core.yaml",
        );
        let o = ex.run(setup_command);
        assert!(matches!(o, Outcome::Warn { .. }), "{o:?}");
        assert!(
            crate::fixture::observed(&o)
                .contains("setup.sh would read /opt/elsewhere/values/nico-core.yaml"),
            "{o:?}"
        );
    }

    /// The TOML's top-level keys against the release's catalogue.
    #[test]
    fn toml_keys_outcomes() {
        const REL: (&str, &str, &str) = (
            "site-def.yaml",
            "infraController: v2026.10.15",
            "infraController: v2.0.10",
        );
        run_cases(
            toml_keys,
            &[
                Case {
                    name: "a release without a catalogue skips naming the ones that have one",
                    splices: &[],
                    want: |o| matches!(o, Outcome::Skip(_)),
                    observed_has: &["no key catalogue for v2026.10.15; releases with one: v2.0.10"],
                },
                Case {
                    name: "the example's keys are all v2.0.10 keys",
                    splices: &[REL],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["of 104 keys set for v2.0.10"],
                },
                Case {
                    name: "a profile-map key given a boolean fails on its type",
                    splices: &[
                        REL,
                        (
                            CORE,
                            "      sitename = \"site1\"\n",
                            "      sitename = \"site1\"\n      bios_profiles = true\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["bios_profiles"],
                },
                Case {
                    name: "a string-valued enum key given a boolean fails on its type",
                    splices: &[
                        REL,
                        (
                            CORE,
                            "      sitename = \"site1\"\n",
                            "      sitename = \"site1\"\n      bgp_leaf_session_password = true\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["bgp_leaf_session_password"],
                },
                Case {
                    name: "a table-valued key given a boolean fails on its type",
                    splices: &[
                        REL,
                        (
                            CORE,
                            "      sitename = \"site1\"\n",
                            "      sitename = \"site1\"\n      auto_machine_repair_plugin = true\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["auto_machine_repair_plugin"],
                },
                Case {
                    name: "a misspelled key fails naming it",
                    splices: &[
                        REL,
                        (
                            CORE,
                            "      sitename = \"site1\"\n",
                            "      sitename = \"site1\"\n      sitenmae = \"typo\"\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["`sitenmae` is not a key of the v2.0.10 config"],
                },
                Case {
                    name: "a malformed VIP annotation does not hide a misspelled key",
                    splices: &[
                        REL,
                        (
                            CORE,
                            "      sitename = \"site1\"\n",
                            "      sitename = \"site1\"\n      sitenmae = \"typo\"\n",
                        ),
                        (
                            CORE,
                            "loadBalancerIPs: 10.10.126.194",
                            "loadBalancerIPs: not-an-ip",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["`sitenmae` is not a key of the v2.0.10 config"],
                },
                Case {
                    name: "a deprecated key warns naming its replacement",
                    splices: &[
                        REL,
                        (
                            CORE,
                            "      sitename = \"site1\"\n",
                            "      sitename = \"site1\"\n      max_concurrent_machine_updates = 20\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &[
                        "`max_concurrent_machine_updates` is deprecated in v2.0.10: use machine_updater",
                    ],
                },
                Case {
                    name: "a value of another type fails naming both types",
                    splices: &[
                        REL,
                        (
                            CORE,
                            "      sitename = \"site1\"\n",
                            "      sitename = \"site1\"\n      tpm_required = \"yes\"\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "`tpm_required` is a string where the v2.0.10 config takes a boolean",
                    ],
                },
                Case {
                    name: "the legacy force_dpu_nic_mode key warns, as a key Core still parses",
                    splices: &[
                        REL,
                        (
                            CORE,
                            "      sitename = \"site1\"\n",
                            "      sitename = \"site1\"\n      force_dpu_nic_mode = false\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &["`force_dpu_nic_mode` is deprecated in v2.0.10"],
                },
                Case {
                    name: "a datetime is not a string",
                    splices: &[
                        REL,
                        (
                            CORE,
                            "      sitename = \"site1\"\n",
                            "      sitename = 2026-11-28\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "`sitename` is a datetime where the v2.0.10 config takes a string",
                    ],
                },
            ],
        );
    }

    #[test]
    fn agreement_outcomes() {
        run_cases(
            agreement,
            &[
                Case {
                    name: "the agreeing set passes",
                    splices: &[],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["keys compared across 3 files, all equal"],
                },
                Case {
                    name: "sitename changed in the TOML fails naming key, values and file",
                    splices: &[(CORE, "sitename = \"site1\"", "sitename = \"site2\"")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["site.name site1 vs nico-core.yaml sitename site2"],
                },
                Case {
                    name: "the API hostname in the Core values is compared with site.apiHostname",
                    splices: &[(
                        CORE,
                        "hostname: api.site1.dc1.example.net",
                        "hostname: api.other.example.net",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "site.apiHostname api.site1.dc1.example.net vs nico-core.yaml nico-api.hostname api.other.example.net",
                    ],
                },
                Case {
                    name: "an external API URL naming another host than apiHostname fails",
                    splices: &[(
                        CORE,
                        "      sitename = \"site1\"\n",
                        "      sitename = \"site1\"\n      external_api_url = \"https://api.other.example.net:443\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "site.apiHostname api.site1.dc1.example.net vs nico-core.yaml external_api_url host api.other.example.net",
                    ],
                },
                Case {
                    name: "the DNS zone differing from the TOML's initial_domain_name fails naming both",
                    splices: &[(
                        "site-def.yaml",
                        "dnsZone: site1.dc1.example.net",
                        "dnsZone: site1.dc1.example.org",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "site.dnsZone site1.dc1.example.org vs nico-core.yaml initial_domain_name site1.dc1.example.net",
                    ],
                },
                Case {
                    name: "the overlay prefixes differing from the TOML's site_fabric_prefixes fails naming both",
                    splices: &[(
                        CORE,
                        "site_fabric_prefixes = [\"10.10.64.0/22\"]",
                        "site_fabric_prefixes = [\"10.10.64.0/23\"]",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.forgeOverlayPrefixes 10.10.64.0/22 vs nico-core.yaml site_fabric_prefixes 10.10.64.0/23",
                    ],
                },
                Case {
                    name: "a split-ASN site agrees when the TOML imports the target with the CP-DPU yaml's routes ASN",
                    splices: &[
                        (
                            CP_DPU,
                            "siteControllerRoutesAsn: 65034",
                            "siteControllerRoutesAsn: 65099",
                        ),
                        (
                            CORE,
                            "{ asn = 65034, vni = 50100 }",
                            "{ asn = 65099, vni = 50100 }",
                        ),
                        (
                            CORE,
                            "{ asn = 65034, vni = 50100 }",
                            "{ asn = 65099, vni = 50100 }",
                        ),
                        (
                            CORE,
                            "{ asn = 65034, vni = 50100 }",
                            "{ asn = 65099, vni = 50100 }",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["all equal"],
                },
                Case {
                    name: "an empty per-pod entry is an absence at its position, not a shorter list",
                    splices: &[(
                        CORE,
                        "      - metallb.universe.tf/loadBalancerIPs: 10.10.126.195\n",
                        "      - metallb.universe.tf/loadBalancerIPs: \"\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.serviceVips.dns[0] 10.10.126.195 vs nico-core.yaml nico-dns.externalService.perPodAnnotations[0] (absent)",
                    ],
                },
                Case {
                    name: "per-pod entries all empty are absences at every position, not a skipped key",
                    splices: &[(
                        CORE,
                        "      - metallb.universe.tf/loadBalancerIPs: 10.10.126.195\n      - metallb.universe.tf/loadBalancerIPs: 10.10.126.196\n",
                        "      - metallb.universe.tf/loadBalancerIPs: \"\"\n      - metallb.universe.tf/loadBalancerIPs: \"\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.serviceVips.dns[0] 10.10.126.195 vs nico-core.yaml nico-dns.externalService.perPodAnnotations[0] (absent)",
                        "network.serviceVips.dns[1] 10.10.126.196 vs nico-core.yaml nico-dns.externalService.perPodAnnotations[1] (absent)",
                    ],
                },
                Case {
                    name: "a second profile importing the site-controller target with another ASN fails too",
                    splices: &[(
                        CORE,
                        "      [fnn.routing_profiles.EXTERNAL]\n      internal = false\n      access_tier = 3\n      route_target_imports = [{ asn = 65034, vni = 50100 }]",
                        "      [fnn.routing_profiles.EXTERNAL]\n      internal = false\n      access_tier = 3\n      route_target_imports = [{ asn = 65035, vni = 50100 }]",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "site.yaml siteControllerRoutesAsn 65034 vs nico-core.yaml route_target_imports asn for vni 50100 65035",
                    ],
                },
                Case {
                    name: "the DPU loopback pool differing from the TOML's lo-ip fails naming both",
                    splices: &[(
                        "site-def.yaml",
                        "dpuLoopback: { prefix: 10.10.62.0/24 }",
                        "dpuLoopback: { prefix: 10.10.62.0/25 }",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.pools.dpuLoopback 10.10.62.0-10.10.62.127 vs nico-core.yaml [pools.lo-ip] addresses 10.10.62.0-10.10.62.255",
                    ],
                },
                Case {
                    name: "a boot-artifact image tag differing from versions.bootArtifacts fails per container",
                    splices: &[(
                        CORE,
                        "boot-artifacts-aarch64:v2026.10.15",
                        "boot-artifacts-aarch64:v2026.10.14",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "versions.bootArtifacts v2026.10.15 vs nico-core.yaml nico-pxe.bootArtifactContainers[1].image tag v2026.10.14",
                    ],
                },
                Case {
                    name: "a service VIP differing from its Service's annotation fails naming both",
                    splices: &[(
                        "site-def.yaml",
                        "unbound: 10.10.126.202",
                        "unbound: 10.10.126.203",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.serviceVips.unbound 10.10.126.203 vs nico-core.yaml unbound.externalService 10.10.126.202",
                    ],
                },
                Case {
                    name: "a dual-stack per-pod entry is compared with both its addresses, not the last",
                    splices: &[(
                        CORE,
                        "    perPodAnnotations:\n      - metallb.universe.tf/loadBalancerIPs: 10.10.126.195\n",
                        "    ipFamilyPolicy: RequireDualStack\n    ipFamilies: [IPv4, IPv6]\n    perPodAnnotations:\n      - metallb.universe.tf/loadBalancerIPs: 10.10.126.195,2001:db8::53\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.serviceVips.dns[0] 10.10.126.195 vs nico-core.yaml nico-dns.externalService.perPodAnnotations[0] 10.10.126.195, 2001:db8::53",
                    ],
                },
                Case {
                    name: "a node ASN override the builder cannot render fails against the rendered ASN",
                    splices: &[(
                        "site-def.yaml",
                        "  bgpAsnEnd: 4244767060",
                        "  asnLayout: { siteControllers: { 1: 4244767061 } }\n  bgpAsnEnd: 4244767060",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nodeId 1's ASN (asnLayout.siteControllers, else bgpAsnStart + 1) 4244767061 vs site.yaml bgpAsnStart + 1, which the builder renders for nodeId 1 4244766861",
                    ],
                },
                Case {
                    name: "a per-pod list shorter than the annotations fails on the missing pod",
                    splices: &[(
                        "site-def.yaml",
                        "ntp: [10.10.126.199, 10.10.126.200, 10.10.126.201]",
                        "ntp: [10.10.126.199, 10.10.126.200]",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.serviceVips.ntp[2] (absent) vs nico-core.yaml nico-ntp.externalService.perPodAnnotations[2] 10.10.126.201",
                    ],
                },
                Case {
                    name: "two per-pod VIPs swapped fail on both pods, not as an equal set",
                    splices: &[(
                        "site-def.yaml",
                        "dns: [10.10.126.195, 10.10.126.196]",
                        "dns: [10.10.126.196, 10.10.126.195]",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.serviceVips.dns[0] 10.10.126.196 vs nico-core.yaml nico-dns.externalService.perPodAnnotations[0] 10.10.126.195",
                        "network.serviceVips.dns[1] 10.10.126.195 vs nico-core.yaml nico-dns.externalService.perPodAnnotations[1] 10.10.126.196",
                    ],
                },
                Case {
                    name: "datacenterAsn changed in site-def fails against both files",
                    splices: &[(
                        "site-def.yaml",
                        "datacenterAsn: 65034",
                        "datacenterAsn: 65035",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.datacenterAsn 65035 vs site.yaml datacenterAsn 65034",
                        "network.datacenterAsn 65035 vs nico-core.yaml datacenter_asn 65034",
                    ],
                },
                Case {
                    name: "the yaml's bgpAsnStart is the MetalLB ASN",
                    splices: &[(
                        "control-plane-dpu/site.yaml",
                        "bgpAsnStart: 4244766860",
                        "bgpAsnStart: 4244766861",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "the MetalLB ASN (asnLayout.siteControllerRoutes or bgpAsnStart) 4244766860 vs site.yaml bgpAsnStart 4244766861",
                    ],
                },
                Case {
                    name: "siteControllerRoutesAsn is the ASN the TOML imports the target with",
                    splices: &[(
                        "control-plane-dpu/site.yaml",
                        "siteControllerRoutesAsn: 65034",
                        "siteControllerRoutesAsn: 65035",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "site.yaml siteControllerRoutesAsn 65035 vs nico-core.yaml route_target_imports asn for vni 50100 65034",
                    ],
                },
                Case {
                    name: "an import the site definition does not name fails",
                    splices: &[(
                        "control-plane-dpu/site.yaml",
                        "    \"65034:101\": {}\n",
                        "    \"65034:101\": {}\n    \"65034:777\": {}\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.fnn.routeTargets no entry 65034:777 vs site.yaml fnn.routeTargetsToImport 65034:777",
                    ],
                },
                Case {
                    name: "the admin table is found by type, whatever its name",
                    splices: &[(CORE, "[networks.admin]", "[networks.management]")],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["all equal"],
                },
                Case {
                    name: "a second admin network elsewhere leaves the planned one compared",
                    splices: &[(
                        CORE,
                        "      [secrets]\n",
                        "      [networks.admin2]\n      type = \"admin\"\n      prefix = \"10.10.200.0/24\"\n      gateway = \"10.10.200.1\"\n      mtu = 9000\n      reserve_first = 5\n\n      [secrets]\n",
                    )],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["all equal"],
                },
                Case {
                    name: "a key absent from the TOML is not a mismatch",
                    splices: &[(
                        CORE,
                        "      [fnn.admin_vpc]\n      enabled = true\n      vpc_vni = 60100\n",
                        "",
                    )],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["all equal"],
                },
            ],
        );
    }

    #[test]
    fn cp_dpu_outcomes() {
        run_cases(
            cp_dpu_rules,
            &[
                Case {
                    name: "the fixture passes",
                    splices: &[],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["site.yaml: 3 nodes, fnn, builder rules hold"],
                },
                Case {
                    name: "a zero siteControllerRoutesAsn fails with the builder's ASN rule",
                    splices: &[(
                        CP_DPU,
                        "siteControllerRoutesAsn: 65034",
                        "siteControllerRoutesAsn: 0",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "'siteControllerRoutesAsn' must be a valid ASN (1-4294967295), got: 0",
                    ],
                },
                Case {
                    name: "an empty ubuntuPasswordHash is a missing one, as the builder's require_field reads it",
                    splices: &[(
                        CP_DPU,
                        "ubuntuPasswordHash: \"$6$rounds=4096$examplesalt$hashedvalue\"",
                        "ubuntuPasswordHash: \"\"",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["'ubuntuPasswordHash' is required"],
                },
                Case {
                    name: "two nodes sharing a hostName fail as the builder refuses them",
                    splices: &[(CP_DPU, "hostName: sc2", "hostName: sc1")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["siteControllerNodes[1]: hostName 'sc1' is not unique"],
                },
                Case {
                    name: "an empty hostName is a missing one",
                    splices: &[(CP_DPU, "hostName: sc3", "hostName: \"\"")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["siteControllerNodes[2]: hostName is required"],
                },
                Case {
                    name: "an IPv6 loopback prefix fails: the ISO builder takes IPv4 only",
                    splices: &[(
                        CP_DPU,
                        "forgeDpuLoopbackPrefix: 10.10.63.128/26",
                        "forgeDpuLoopbackPrefix: fd00:11::/64",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["forgeDpuLoopbackPrefix fd00:11::/64 is IPv6"],
                },
                Case {
                    name: "fnn removed with SMN pinned on the DPU fails",
                    splices: &[
                        (
                            "site-def.yaml",
                            "  build-host: Yes\n",
                            "  build-host: Yes\n  smn: SMN on the control-plane DPU\n",
                        ),
                        (
                            CP_DPU,
                            "fnn:\n  controlPlaneVni: 60020\n  vpcVrfLoopbackPrefix: 10.10.255.0/24\n  commonManagedNodeBmcRouteTarget: 900\n  commonSiteControllerRouteTarget: 50100\n  commonAdminNetworkTarget: 50400\n  routeTargetsToImport:\n    \"65034:101\": {}\n",
                            "",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["no fnn block"],
                },
                Case {
                    name: "fnn without vpcVrfLoopbackPrefix fails naming the field",
                    splices: &[(CP_DPU, "  vpcVrfLoopbackPrefix: 10.10.255.0/24\n", "")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["fnn.vpcVrfLoopbackPrefix"],
                },
                Case {
                    name: "routeTargetsToImport as a sequence fails with the builder's message",
                    splices: &[(
                        CP_DPU,
                        "  routeTargetsToImport:\n    \"65034:101\": {}\n",
                        "  routeTargetsToImport:\n    - \"65034:101\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["'fnn.routeTargetsToImport' must be a map"],
                },
                Case {
                    name: "a placeholder MAC warns",
                    splices: &[(CP_DPU, "mac: aa:bb:cc:dd:ee:02", "mac: aa:aa:aa:aa:aa:aa")],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &["sc2: mac aa:aa:aa:aa:aa:aa is the sample's placeholder"],
                },
                Case {
                    name: "an unknown key fails as the builder would",
                    splices: &[(
                        CP_DPU,
                        "siteControllerMtuSize: 9000",
                        "siteControllerMtuSize: 9000\nmtu: 9000",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["unknown field `mtu`"],
                },
                Case {
                    name: "no DPU skips",
                    splices: &[(
                        "site-def.yaml",
                        "dpu-in-the-site-controllers: BF3 DPU in DPU mode",
                        "dpu-in-the-site-controllers: no DPU",
                    )],
                    want: |o| matches!(o, Outcome::Skip(_)),
                    observed_has: &["no ISO is built"],
                },
            ],
        );
    }
}

/// The host kind whose DPU is used as a plain NIC, which `dpu_policy = "nic"` expresses. A
/// host booting from its onboard NIC keeps its DPU managed for the data plane, so it is
/// not one of them.
const NIC_KINDS: [&str; 1] = ["DPU hosts NICo flips to NIC mode"];
/// Host kinds that boot on HostInband and need a `hostinband` segment.
const INBAND_KINDS: [&str; 3] = [
    "DPU hosts booting from an onboard NIC",
    "Zero-DPU hosts",
    "DPU hosts NICo flips to NIC mode",
];
const ADMIN_KIND: &str = "DPU hosts booting through the DPU on the Admin segment";

/// The NICo TOML against the rows that are not another check's: segments per host kind,
/// the DPU policy, route targets, security prefixes, and the tables the decisions select.
/// Every top-level key of the TOML against the catalogue of the release the site targets.
fn toml_keys(ctx: &Ctx) -> eyre::Result<Outcome> {
    let release = ctx.sd.versions.infra_controller.as_str();
    let Some(catalogue) = crate::toml_keys::for_release(release) else {
        return Ok(Outcome::Skip(format!(
            "no key catalogue for {release}; releases with one: {}",
            crate::toml_keys::releases().join(", ")
        )));
    };
    let core = collaterals::core_values(ctx)?;
    let mut problems: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut set = 0;
    for (name, value) in &core.toml {
        match catalogue.key(name) {
            None => problems.push(format!(
                "`{name}` is not a key of the {} config",
                catalogue.release
            )),
            Some(key) => {
                set += 1;
                if !key.kind.accepts(value) {
                    problems.push(format!(
                        "`{name}` is {} where the {} config takes {}",
                        crate::toml_keys::type_name(value),
                        catalogue.release,
                        key.kind.name()
                    ));
                }
                if let Some(why) = &key.deprecated {
                    warnings.push(format!(
                        "`{name}` is deprecated in {}: {why}",
                        catalogue.release
                    ));
                }
            }
        }
    }
    let observed = format!(
        "{set} of {} keys set for {}",
        catalogue.keys.len(),
        catalogue.release
    );
    if !problems.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{observed}; {}", problems.join("; ")),
            fix: "fix or drop the key in the TOML, or correct versions.infraController".to_string(),
        });
    }
    if !warnings.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{observed}; {}", warnings.join("; ")),
            fix: "move to the replacement the release names".to_string(),
        });
    }
    Ok(Outcome::Pass(observed))
}

fn toml_rules(ctx: &Ctx) -> eyre::Result<Outcome> {
    let core = match collaterals::core_values(ctx) {
        Ok(c) => c,
        Err(e) => {
            return Ok(Outcome::Fail {
                observed: format!("{e:#}"),
                fix: "fix the TOML under nico-api.siteConfig.nicoApiSiteConfig at the line quoted"
                    .to_string(),
            });
        }
    };
    let t = &core.toml;
    let name = core
        .path
        .file_name()
        .map(|x| x.to_string_lossy().into_owned())
        .unwrap_or_default();
    let n = &ctx.sd.network;
    let mut problems: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let get = |path: &str| -> Option<&toml::Value> {
        let mut v = t.get(path.split('.').next()?)?;
        for k in path.split('.').skip(1) {
            v = v.get(k)?;
        }
        Some(v)
    };

    if t.get("sitename").and_then(toml::Value::as_str).is_none() {
        problems.push("sitename missing".to_string());
    }

    let kinds: Vec<String> = ctx
        .decision("managed-host-boot-paths")
        .map(<[String]>::to_vec)
        .unwrap_or_default();
    let networks = t.get("networks").and_then(toml::Value::as_table);
    let types: Vec<(&str, &str)> = networks
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| {
            v.get("type")
                .and_then(toml::Value::as_str)
                .map(|ty| (k.as_str(), ty))
        })
        .collect();
    if kinds.iter().any(|k| k == ADMIN_KIND) && !types.iter().any(|(_, ty)| *ty == "admin") {
        problems.push(
            "no [networks.*] with type = \"admin\" for the hosts booting through the DPU"
                .to_string(),
        );
    }
    if kinds.iter().any(|k| INBAND_KINDS.contains(&k.as_str()))
        && !types.iter().any(|(_, ty)| *ty == "hostinband")
    {
        problems.push(
            "no [networks.*] with type = \"hostinband\" for the hosts booting on HostInband"
                .to_string(),
        );
    }
    for (k, v) in networks.into_iter().flatten() {
        if let Some(mtu) = v.get("mtu").and_then(toml::Value::as_integer)
            && mtu > i64::from(n.path_mtu)
        {
            problems.push(format!(
                "[networks.{k}] mtu {mtu} exceeds pathMtu {}",
                n.path_mtu
            ));
        }
    }

    // The site-wide policy is the default for every host; a per-host `nic` or `ignore` in
    // the expected machines overrides it, while a per-host `manage` defers to it. A fleet of
    // one kind can state its policy site-wide; a mixed fleet keeps `manage` site-wide for
    // the hosts booting through the DPU and sets the others per host, which no collateral
    // read here shows.
    let all_of = |pred: &dyn Fn(&str) -> bool| !kinds.is_empty() && kinds.iter().all(|k| pred(k));
    let nic_only = all_of(&|k| NIC_KINDS.contains(&k));
    let zero_dpu_only = all_of(&|k| k == "Zero-DPU hosts");
    let overrides = |k: &str| NIC_KINDS.contains(&k) || k == "Zero-DPU hosts";
    // The kinds set per host, and the kinds that boot through a managed DPU.
    let overridden: Vec<&str> = kinds
        .iter()
        .map(String::as_str)
        .filter(|k| overrides(k))
        .collect();
    let managed = kinds.iter().any(|k| !overrides(k));
    // The site-wide key by release: `[site_explorer] dpu_policy` (`manage`, `nic`,
    // `ignore`, the older spellings as aliases) on current Core, `[site_explorer]
    // dpu_mode` (`dpu_mode`, `nic_mode`, `no_dpu`) at v2.0.10, where `dpu_policy` is a
    // key Core does not read and every host is left managed. The release's catalogue
    // (`values:`) names the key and spellings it reads; a release without one is read
    // with both keys and every spelling.
    let catalogue = crate::toml_keys::for_release(&ctx.sd.versions.infra_controller);
    let release = ctx.sd.versions.infra_controller.as_str();
    const DPU_KEYS: [&str; 2] = ["dpu_policy", "dpu_mode"];
    let read_key = catalogue.and_then(|c| {
        DPU_KEYS
            .into_iter()
            .find(|k| c.accepted(&format!("site_explorer.{k}")).is_some())
    });
    let accepted: Vec<&str> = read_key
        .and_then(|k| catalogue?.accepted(&format!("site_explorer.{k}")))
        .map(|a| a.iter().map(String::as_str).collect())
        .unwrap_or_else(|| {
            vec![
                "manage",
                "nic",
                "ignore",
                "dpu_mode",
                "nic_mode",
                "no_dpu",
                "use_as_nic",
            ]
        });
    // The spelling of each policy as the release writes it, in the messages.
    let spelled = |canonical: &str| -> String {
        match (read_key, canonical) {
            (Some("dpu_mode"), "manage") => "dpu_mode".to_string(),
            (Some("dpu_mode"), "nic") => "nic_mode".to_string(),
            (Some("dpu_mode"), "ignore") => "no_dpu".to_string(),
            _ => canonical.to_string(),
        }
    };
    let canonical = |p: &str| -> Option<&'static str> {
        match p {
            "manage" | "dpu_mode" => Some("manage"),
            "nic" | "nic_mode" | "use_as_nic" => Some("nic"),
            "ignore" | "no_dpu" => Some("ignore"),
            _ => None,
        }
    };
    let dpu_paths: Vec<String> = DPU_KEYS
        .iter()
        .map(|k| format!("site_explorer.{k}"))
        .collect();
    let set: Vec<(&str, &toml::Value)> = DPU_KEYS
        .iter()
        .zip(&dpu_paths)
        .filter_map(|(k, p)| get(p).map(|v| (*k, v)))
        .collect();
    // The key named in the messages: the one set, else the one the release reads.
    let key_name = set
        .first()
        .map_or(read_key.unwrap_or("dpu_policy"), |(k, _)| *k);
    let mut policy: Option<&str> = None;
    match set.as_slice() {
        [] => {}
        [_, _, ..] => problems.push(format!(
            "[site_explorer] dpu_policy and dpu_mode both set; Core reads one key ({})",
            read_key.unwrap_or("dpu_policy, dpu_mode as its alias")
        )),
        [(k, _)] if read_key.is_some_and(|r| r != *k) => problems.push(format!(
            "[site_explorer] {k} is not a key Core {release} reads (it reads {}); the policy would be ignored and every host left managed",
            read_key.unwrap_or_default()
        )),
        [(k, v)] => match v.as_str() {
            None => problems.push(format!(
                "[site_explorer] {k} is a TOML {}, Core reads a string",
                crate::toml_keys::type_name(v)
            )),
            Some(p) if !accepted.contains(&p) || canonical(p).is_none() => {
                problems.push(format!(
                    "[site_explorer] {k} {p} is not one Core{} reads ({})",
                    read_key.map_or(String::new(), |_| format!(" {release}")),
                    accepted.join(", ")
                ));
            }
            Some(p) => policy = canonical(p),
        },
    }
    // Each kind set per host with the override it needs.
    let per_host = |needs: &[(&str, &str)]| {
        let list: Vec<String> = needs
            .iter()
            .map(|(who, need)| format!("{who} need {key_name} {}", spelled(need)))
            .collect();
        format!(
            "[site_explorer] {key_name} {} applies site-wide; {} per host in the expected machines, which is not verified here",
            policy.map_or_else(|| format!("absent ({})", spelled("manage")), spelled),
            list.join(" and ")
        )
    };
    const NIC_HOSTS: &str = "the hosts whose DPUs serve as NICs";
    // A key set and refused above is judged by that problem alone.
    let refused = !set.is_empty() && policy.is_none();
    match policy {
        _ if refused => {}
        _ if zero_dpu_only => match policy {
            Some("ignore") => {}
            Some(p) => problems.push(format!(
                "[site_explorer] {key_name} {}, a zero-DPU fleet needs {}",
                spelled(p),
                spelled("ignore")
            )),
            None => warnings.push(format!(
                "[site_explorer] {key_name} absent; a zero-DPU fleet needs {}",
                spelled("ignore")
            )),
        },
        _ if nic_only => match policy {
            Some("nic") => {}
            Some("ignore") => problems.push(format!(
                "[site_explorer] {key_name} {}, a fleet whose DPUs serve as NICs needs {}",
                spelled("ignore"),
                spelled("nic")
            )),
            _ => warnings.push(per_host(&[(NIC_HOSTS, "nic")])),
        },
        // Hosts boot through the DPU: the site-wide policy has to leave them managed.
        Some(p) if p != "manage" && managed => problems.push(format!(
            "[site_explorer] {key_name} {} would apply to the hosts booting through the DPU, which need {}; set the {} per host instead",
            spelled(p),
            spelled("manage"),
            if overridden.is_empty() { "exceptions" } else { "other kinds" }
        )),
        // No host needs a managed DPU: the site-wide policy serves one kind, the other is
        // set per host.
        Some("nic") if !managed && !kinds.is_empty() => {
            warnings.push(per_host(&[("Zero-DPU hosts", "ignore")]));
        }
        Some("ignore") if !managed && !kinds.is_empty() => {
            warnings.push(per_host(&[(NIC_HOSTS, "nic")]));
        }
        _ if !overridden.is_empty() => {
            let needs: Vec<(&str, &str)> = overridden
                .iter()
                .map(|k| (*k, if *k == "Zero-DPU hosts" { "ignore" } else { "nic" }))
                .collect();
            warnings.push(per_host(&needs));
        }
        _ => {}
    }

    let dc = i64::from(n.datacenter_asn);
    // The site-controller target may be imported with the CP-DPU yaml's
    // `siteControllerRoutesAsn` where that differs from the datacenter ASN;
    // `config.sitedef.agreement` compares the two files on it.
    let sc_target = n
        .fnn
        .as_ref()
        .and_then(|f| f.route_targets.get("siteController"))
        .map(|v| i64::from(*v));
    let sc_asn = collaterals::cp_dpu_site_yaml_if_dpu(ctx)?
        .and_then(|cp| cp.site.site_controller_routes_asn)
        .map(i64::from);
    let mut profiles: Vec<(String, &toml::Value)> = get("fnn.routing_profiles")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .map(|(k, v)| (format!("[fnn.routing_profiles.{k}]"), v))
        .collect();
    if let Some(p) = get("fnn.admin_vpc.routing_profile") {
        profiles.push(("[fnn.admin_vpc.routing_profile]".to_string(), p));
    }
    for (label, p) in &profiles {
        for key in ["route_target_imports", "route_targets_on_exports"] {
            for rt in p
                .get(key)
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(asn) = rt.get("asn").and_then(toml::Value::as_integer)
                    && asn != dc
                {
                    let sc_import = key == "route_target_imports"
                        && rt.get("vni").and_then(toml::Value::as_integer) == sc_target
                        && sc_target.is_some()
                        && Some(asn) == sc_asn;
                    if !sc_import {
                        problems.push(format!("{label} {key} asn {asn}, datacenterAsn is {dc}"));
                    }
                }
            }
        }
    }
    if let (Some(fnn), Some(p)) = (&n.fnn, get("fnn.admin_vpc.routing_profile"))
        && let Some(want) = fnn.route_targets.get("adminNetwork")
    {
        let exports: Vec<i64> = p
            .get("route_targets_on_exports")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|rt| rt.get("vni").and_then(toml::Value::as_integer))
            .collect();
        if !exports.contains(&i64::from(*want)) {
            problems.push(format!(
                "[fnn.admin_vpc.routing_profile] route_targets_on_exports {exports:?} lacks routeTargets.adminNetwork {want}"
            ));
        }
    }

    let deny: Vec<IpNet> = t
        .get("deny_prefixes")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .filter_map(|s| s.parse().ok())
        .collect();
    let mut required: Vec<(String, IpNet)> = n
        .segments
        .control_plane_oob_labelled()
        .into_iter()
        .map(|(suffix, o)| (format!("controlPlaneOob{suffix}"), o.prefix))
        .collect();
    required.extend(
        n.segments
            .managed_host_bmc
            .iter()
            .map(|s| (format!("managedHostBmc {}", s.switch_name), s.prefix)),
    );
    for (label, p) in required {
        if !covered_by(&p, &deny) {
            problems.push(format!("deny_prefixes lacks the {label} prefix {p}"));
        }
    }

    if t.contains_key("anycast_site_prefixes") {
        warnings.push("anycast_site_prefixes is deprecated".to_string());
    }
    for (option, table) in [
        ("UFM", "ib_config"),
        ("NVLink partitioning", "nvlink_config"),
        ("Tracing", "tracing"),
    ] {
        if ctx.decided("optional-components", option) && !t.contains_key(table) {
            warnings.push(format!("[{table}] absent while {option} is ticked"));
        }
    }
    // UFM manages the fabrics `[ib_fabrics.<name>]` describes: at least one, each with its
    // endpoints; fabrics described with UFM unticked are dead configuration.
    let fabrics = get("ib_fabrics").and_then(toml::Value::as_table);
    if ctx.decided("optional-components", "UFM") {
        match fabrics {
            Some(f) if !f.is_empty() => {
                for (name, fabric) in f {
                    let endpoints = fabric
                        .get("endpoints")
                        .and_then(toml::Value::as_array)
                        .map_or(0, Vec::len);
                    if endpoints == 0 {
                        problems.push(format!(
                            "[ib_fabrics.{name}] has no endpoints while UFM is ticked"
                        ));
                    }
                }
            }
            _ => problems.push("[ib_fabrics] has no fabric while UFM is ticked".to_string()),
        }
    } else if ctx.decision("optional-components").is_some()
        && fabrics.is_some_and(|f| !f.is_empty())
    {
        warnings.push("[ib_fabrics] describes fabrics while UFM is not ticked".to_string());
    }
    // A plaintext listener: unencrypted admin API, client certificates do not authorise.
    // Core matches the spelling exactly and reads any other as TLS (`#[serde(other)]`).
    match get("listen_mode").and_then(toml::Value::as_str) {
        Some(mode @ ("plaintext_http1" | "plaintext_http2")) => warnings.push(format!(
            "listen_mode {mode}: the admin API is unencrypted on the listener and client certificates do not authorise"
        )),
        Some("tls") | None => {}
        Some(mode) => warnings.push(format!(
            "listen_mode {mode} is not a value Core reads (tls, plaintext_http1, plaintext_http2); Core listens with TLS"
        )),
    }
    // Component-manager backends: an rms role needs a rack profile with a supported product
    // family and that role's vendor; an nsm role needs the NSM URL; mock is not for a site.
    if let Some(cm) = get("component_manager").and_then(toml::Value::as_table) {
        let profiles = get("rack_profiles").and_then(toml::Value::as_table);
        let supported = |p: &toml::Value| {
            matches!(
                p.get("product_family").and_then(toml::Value::as_str),
                Some("gb200" | "gb300")
            )
        };
        let has_vendor = |p: &toml::Value, role: &str| {
            p.get("rack_capabilities")
                .and_then(|c| c.get(role))
                .and_then(|r| r.get("vendor"))
                .and_then(toml::Value::as_str)
                .is_some_and(|v| !v.trim().is_empty())
        };
        let families_ok = profiles.is_some_and(|ps| ps.values().any(supported));
        for (field, role) in crate::derived::COMPONENT_MANAGER_ROLES {
            let backend = cm
                .get(field)
                .and_then(toml::Value::as_str)
                .map_or("rms".to_string(), str::to_lowercase);
            match backend.as_str() {
                "rms" => {
                    if !families_ok {
                        problems.push(format!(
                            "[component_manager] {field} rms with no [rack_profiles.*] product_family gb200 or gb300"
                        ));
                    }
                    let vendor =
                        profiles.is_some_and(|ps| ps.values().any(|p| has_vendor(p, role)));
                    if !vendor {
                        problems.push(format!(
                            "[component_manager] {field} rms with no [rack_profiles.*.rack_capabilities.{role}] vendor"
                        ));
                    }
                    // Both on one profile: the backend serves a profile, not the union.
                    let together = profiles
                        .is_some_and(|ps| ps.values().any(|p| supported(p) && has_vendor(p, role)));
                    if families_ok && vendor && !together {
                        problems.push(format!(
                            "[component_manager] {field} rms: no [rack_profiles.*] of product_family gb200 or gb300 states a [rack_capabilities.{role}] vendor (the family and the vendor are on different profiles)"
                        ));
                    }
                }
                "nsm" => {
                    if get("component_manager.nsm.url")
                        .and_then(toml::Value::as_str)
                        .is_none_or(|u| u.trim().is_empty())
                    {
                        problems.push(format!(
                            "[component_manager] {field} nsm with no [component_manager.nsm] url"
                        ));
                    }
                }
                "core" | "psm" => {}
                "mock" => problems.push(format!(
                    "[component_manager] {field} mock is a test backend, not a site's"
                )),
                other => problems.push(format!(
                    "[component_manager] {field} {other} is not rms, core, nsm, psm or mock"
                )),
            }
        }
    }
    // The default tenant routing profile has to be one the TOML defines.
    if let Some(profiles) = get("fnn.routing_profiles").and_then(toml::Value::as_table) {
        let name = get("default_tenant_routing_profile_type")
            .and_then(toml::Value::as_str)
            .unwrap_or("EXTERNAL");
        if !profiles.contains_key(name) {
            problems.push(format!(
                "default_tenant_routing_profile_type {name}{} names no [fnn.routing_profiles.*] table",
                if get("default_tenant_routing_profile_type").is_none() {
                    " (Core's default)"
                } else {
                    ""
                }
            ));
        }
    }

    // `[secrets.kms] active` has to name a configured provider, whatever is pinned.
    if let Some(active) = get("secrets.kms.active").and_then(toml::Value::as_str)
        && !get("secrets.kms.providers")
            .and_then(toml::Value::as_table)
            .is_some_and(|p| p.contains_key(active))
    {
        problems.push(format!(
            "[secrets.kms] active {active} names no [secrets.kms.providers.*] table"
        ));
    }
    if ctx.decided("credential-store", "Postgres envelope-encrypted") {
        let writer = get("secrets.writer").and_then(toml::Value::as_str);
        if writer != Some("postgres") {
            problems.push(format!(
                "[secrets] writer {}, credential-store is Postgres envelope-encrypted",
                writer.unwrap_or("absent")
            ));
        }
    } else if ctx.decided("credential-store", "Vault KV")
        && get("secrets.writer").and_then(toml::Value::as_str) == Some("postgres")
    {
        problems.push("[secrets] writer postgres, credential-store is Vault KV".to_string());
    }
    // Absent is Core's default (off); a present value that is not a boolean is what Core
    // rejects, not the default.
    match t.get("attestation_enabled").map(toml::Value::as_bool) {
        Some(None) => problems.push("attestation_enabled is not a boolean".to_string()),
        present => {
            let attestation = present.flatten().unwrap_or(false);
            if ctx.decided("measured-boot-attestation", "On") != attestation
                && ctx.decision("measured-boot-attestation").is_some()
            {
                problems.push(format!(
                    "attestation_enabled {attestation}, measured-boot-attestation decided otherwise"
                ));
            }
            // The register's rule between `measured-boot-attestation` and `tpm-required`,
            // held against the TOML's own values whether or not either is pinned: absent,
            // `tpm_required` is Core's default, true.
            let tpm_required = t
                .get("tpm_required")
                .and_then(toml::Value::as_bool)
                .unwrap_or(true);
            if attestation && !tpm_required {
                problems.push(
                    "attestation_enabled true with tpm_required false: attestation reads the TPM, so a site registering machines without one cannot attest them"
                        .to_string(),
                );
            }
        }
    }
    // Absent is Core's default (off); a present value that is not a boolean is what Core
    // rejects, not the default.
    let route_servers = match t.get("enable_route_servers").map(toml::Value::as_bool) {
        Some(None) => {
            problems.push("enable_route_servers is not a boolean".to_string());
            false
        }
        present => present.flatten().unwrap_or(false),
    };
    if ctx.decided("evpn-overlay-peering", "Route servers") != route_servers
        && ctx.decision("evpn-overlay-peering").is_some()
    {
        problems.push(format!(
            "enable_route_servers {route_servers}, evpn-overlay-peering decided otherwise"
        ));
    }

    if !problems.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{name}: {}", problems.join("; ")),
            fix: "edit the TOML key named under nicoApiSiteConfig".to_string(),
        });
    }
    if !warnings.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{name}: {}", warnings.join("; ")),
            fix: "review the TOML key named".to_string(),
        });
    }
    Ok(Outcome::Pass(format!(
        "{name}: TOML parses, {} tables, rules hold",
        t.len()
    )))
}

/// The lines of `forwarders.conf` that name an upstream resolver, comments dropped.
fn forward_addrs(conf: &str) -> Vec<String> {
    conf.lines()
        .map(uncommented)
        .filter_map(|l| l.trim().strip_prefix("forward-addr:"))
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect()
}

/// An unbound configuration line without its `#` comment.
fn uncommented(line: &str) -> &str {
    line.split_once('#').map_or(line, |(code, _)| code)
}

/// The `localConfig` files the unbound chart's ConfigMap renders (helm/charts/unbound/
/// templates/configmap.yaml); a key outside this list is written nowhere.
const UNBOUND_RENDERED_CONFS: [&str; 5] = [
    "access_control.conf",
    "extended_statistics.conf",
    "verbosity.conf",
    "nico_local_unknowndomain.conf",
    "forwarders.conf",
];

/// The `local-data: "<name>. [<ttl>] [IN] A <address>"` records (A or AAAA; the TTL and the
/// class are optional, as unbound reads them) in the `*.conf` strings under
/// `unbound.localConfig` that the chart renders, by name without the trailing dot: the raw
/// way to state what the chart's structured `localData` list states, which some sites
/// write directly.
/// Kea's JSON with its comments removed: `//` and `#` to the end of the line, `/* */`
/// blocks; none of them inside a string. A block comment left open is Kea's parse error.
/// `text` (JSON with comments removed) less a comma that only white space separates from
/// the `]` or `}` closing its list or map, which Kea 2.2 reads past; strings are kept.
/// The first key repeated within one JSON object of `text`, by its path, if any
/// (`Dhcp4.hooks-libraries[0].parameters.nico-nameservers`). Walked with a seed so no
/// value is built; text that is not JSON yields none, the strict parse reporting it.
fn json_repeated_key(text: &str) -> Option<String> {
    struct Walk<'a> {
        path: &'a mut Vec<String>,
        found: &'a mut Option<String>,
    }
    impl<'de> serde::de::DeserializeSeed<'de> for Walk<'_> {
        type Value = ();
        fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de> serde::de::Visitor<'de> for Walk<'_> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON value")
        }
        fn visit_bool<E>(self, _: bool) -> Result<(), E> {
            Ok(())
        }
        fn visit_i64<E>(self, _: i64) -> Result<(), E> {
            Ok(())
        }
        fn visit_u64<E>(self, _: u64) -> Result<(), E> {
            Ok(())
        }
        fn visit_f64<E>(self, _: f64) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_unit<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            let mut i = 0;
            loop {
                self.path.push(format!("[{i}]"));
                let next = seq.next_element_seed(Walk {
                    path: self.path,
                    found: self.found,
                })?;
                self.path.pop();
                if next.is_none() {
                    return Ok(());
                }
                i += 1;
            }
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !seen.insert(key.clone()) && self.found.is_none() {
                    let mut path = self.path.join(".").replace(".[", "[");
                    if !path.is_empty() {
                        path.push('.');
                    }
                    *self.found = Some(format!("{path}{key}"));
                }
                self.path.push(key);
                map.next_value_seed(Walk {
                    path: self.path,
                    found: self.found,
                })?;
                self.path.pop();
            }
            Ok(())
        }
    }
    let (mut path, mut found) = (Vec::new(), None);
    let mut de = serde_json::Deserializer::from_str(text);
    serde::de::DeserializeSeed::deserialize(
        Walk {
            path: &mut path,
            found: &mut found,
        },
        &mut de,
    )
    .ok();
    found
}

/// Whether a values entry is truthy to a Helm `if`: anything but `null`, false, zero, an
/// empty string and an empty map or list.
fn helm_truthy(v: &serde_yaml::Value) -> bool {
    match v {
        serde_yaml::Value::Null => false,
        serde_yaml::Value::Bool(b) => *b,
        serde_yaml::Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        serde_yaml::Value::String(s) => !s.is_empty(),
        serde_yaml::Value::Sequence(s) => !s.is_empty(),
        serde_yaml::Value::Mapping(m) => !m.is_empty(),
        serde_yaml::Value::Tagged(t) => helm_truthy(&t.value),
    }
}

/// The kind of a values entry, as a message names it.
fn yaml_kind(v: &serde_yaml::Value) -> &'static str {
    match v {
        serde_yaml::Value::Null => "null",
        serde_yaml::Value::Bool(_) => "boolean",
        serde_yaml::Value::Number(_) => "number",
        serde_yaml::Value::String(_) => "string",
        serde_yaml::Value::Sequence(_) => "list",
        serde_yaml::Value::Mapping(_) => "map",
        serde_yaml::Value::Tagged(_) => "tagged value",
    }
}

fn without_trailing_commas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    let bytes = text.as_bytes();
    for (i, c) in text.char_indices() {
        if in_string {
            out.push(c);
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            ',' => {
                let rest = &text[i + 1..];
                let next = rest.trim_start().as_bytes().first();
                if !matches!(next, Some(b']' | b'}')) {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }
    debug_assert!(out.len() <= bytes.len());
    out
}

fn without_kea_comments(text: &str) -> Result<String, &'static str> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '#' => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                let mut closed = false;
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        closed = true;
                        break;
                    }
                    prev = n;
                }
                if !closed {
                    return Err("an unterminated /* comment");
                }
                // Kea's lexer ends a token at a comment: `1/* c */2` is two tokens, not 12.
                out.push(' ');
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

/// Whether Kea's `<?include "file"?>` directive appears in the configuration proper, not
/// inside a comment or a string.
fn kea_includes(text: &str) -> bool {
    let Ok(code) = without_kea_comments(text) else {
        // Unreadable as a whole; the parse reports it.
        return false;
    };
    let mut in_string = false;
    let mut escaped = false;
    for (i, c) in code.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
        } else if c == '"' {
            in_string = true;
        } else if code[i..].starts_with("<?include") {
            return true;
        }
    }
    false
}

fn raw_local_data(core: &collaterals::Values) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let confs = core
        .get("unbound.localConfig")
        .and_then(serde_yaml::Value::as_mapping);
    for (key, text) in confs.into_iter().flatten() {
        if !key
            .as_str()
            .is_some_and(|k| UNBOUND_RENDERED_CONFS.contains(&k))
        {
            continue;
        }
        let Some(text) = text.as_str() else { continue };
        for line in text.lines().map(uncommented) {
            let Some(rest) = line.trim().strip_prefix("local-data:") else {
                continue;
            };
            let record = rest.trim().trim_matches('"');
            let words: Vec<&str> = record.split_whitespace().collect();
            let Some((name, mut rest)) = words.split_first() else {
                continue;
            };
            if rest
                .first()
                .is_some_and(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit()))
            {
                rest = &rest[1..];
            }
            if rest.first().is_some_and(|w| w.eq_ignore_ascii_case("IN")) {
                rest = &rest[1..];
            }
            let [rtype, address] = rest else { continue };
            // DNS names compare without regard to case.
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            if rtype.eq_ignore_ascii_case("A") || rtype.eq_ignore_ascii_case("AAAA") {
                // Unbound refuses an address of the other family in the record: such a
                // record is kept as an answer the name should not have, so it is reported.
                let want_v4 = rtype.eq_ignore_ascii_case("A");
                let answer = match address.parse::<IpAddr>() {
                    Ok(ip) if ip.is_ipv4() == want_v4 => address.to_string(),
                    Ok(_) => format!(
                        "{address} (an IPv{} address in an {} record, which unbound refuses)",
                        if want_v4 { "6" } else { "4" },
                        rtype.to_ascii_uppercase()
                    ),
                    Err(_) => format!("{address} (not an address)"),
                };
                match out.iter_mut().find(|(n, _)| *n == name) {
                    Some((_, addrs)) => addrs.push(answer),
                    None => out.push((name, vec![answer])),
                }
            }
        }
    }
    out
}

/// The Helm values against each other: the service VIPs Kea and unbound hand out, the
/// Vault seeds, and the REST, site-agent and certificate settings the decisions select.
fn helm_prereqs_rules(ctx: &Ctx) -> eyre::Result<Outcome> {
    let hv = collaterals::helm_prereqs_values(ctx)?;
    let core = collaterals::core_values_tree(ctx)?;
    let m = collaterals::metallb_config(ctx)?;
    let n = &ctx.sd.network;
    let mut problems: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut rules = 0;
    let core_name = core.name();

    // BGPPeer selectors name site controllers.
    rules += 1;
    for p in m.iter().flat_map(|m| m.peers.iter()) {
        for h in &p.hostnames {
            if !ctx
                .sd
                .hosts
                .site_controllers
                .iter()
                .any(|c| &c.host_name == h)
            {
                problems.push(format!(
                    "BGPPeer {} selects hostname {h}, not a site controller",
                    p.name
                ));
            }
        }
    }

    // One per-pod VIP per replica.
    // An empty annotation is the chart's placeholder: no VIP, as `collect_vips` reads it;
    // only the spelling MetalLB 0.14.5 reads pins anything.
    // A Service switched off is not rendered, so its annotation pins nothing.
    // Every chart defaults `externalService.enabled` to false, so an omitted key leaves the
    // Service unrendered like an explicit false.
    let disabled = |path: &str| core.bool(&format!("{path}.enabled")) != Some(true);
    let lb = |path: &str| -> Option<String> {
        if disabled(path) {
            return None;
        }
        let annotations = core.get(&format!("{path}.annotations"))?;
        annotations
            .get(collaterals::LB_ANNOTATIONS[0])?
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    // By position: the chart renders replica i from entry i, so an empty entry leaves that
    // replica unpinned whatever the later entries hold. Only the spelling the installed
    // MetalLB reads pins anything.
    let per_pod = |svc: &str| -> Vec<Option<String>> {
        core.get(&format!("{svc}.externalService.perPodAnnotations"))
            .and_then(serde_yaml::Value::as_sequence)
            .into_iter()
            .flatten()
            .map(|a| {
                a.get(collaterals::LB_ANNOTATIONS[0])
                    .and_then(serde_yaml::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .collect()
    };
    for (svc, default_replicas) in [("nico-dns", 2u64), ("nico-ntp", 3u64)] {
        rules += 1;
        // The pins count only for a Service the deployment renders: the per-pod Services
        // need `externalService.enabled: true` (both charts default it to false), and the
        // nico-ntp subchart itself is conditional in the umbrella chart.
        let planned = if svc == "nico-dns" { "dns" } else { "ntp" };
        if svc == "nico-ntp" && core.bool("nico-ntp.enabled") == Some(false) {
            problems.push(format!(
                "{core_name}: nico-ntp.enabled is false, so the nico-ntp subchart is not deployed and nothing serves network.serviceVips.ntp"
            ));
            continue;
        }
        if disabled(&format!("{svc}.externalService")) {
            problems.push(format!(
                "{core_name}: {svc}.externalService.enabled is omitted or false, so no per-pod Service serves network.serviceVips.{planned}"
            ));
            continue;
        }
        let replicas = core
            .u64(&format!("{svc}.replicas"))
            .unwrap_or(default_replicas);
        let entries = per_pod(svc);
        if entries.len() as u64 != replicas {
            problems.push(format!(
                "{core_name}: {svc} has {} per-pod VIPs for {replicas} replicas",
                entries.len()
            ));
        }
        for (i, e) in entries.iter().enumerate() {
            if e.is_none() && (i as u64) < replicas {
                problems.push(format!(
                    "{core_name}: {svc} per-pod entry {i} pins no VIP, so replica {i} takes any address"
                ));
            }
        }
        let vips: Vec<String> = entries.iter().flatten().cloned().collect();
        // Each replica's Service asks MetalLB for its own address; a repeated one is refused,
        // whatever its spelling.
        let parsed: Vec<Option<IpAddr>> = vips.iter().map(|v| v.parse().ok()).collect();
        for (i, v) in vips.iter().enumerate() {
            let same = |j: usize| match (&parsed[i], &parsed[j]) {
                (Some(a), Some(b)) => a == b,
                _ => vips[j] == *v,
            };
            if (0..i).any(same) {
                problems.push(format!(
                    "{core_name}: {svc} per-pod VIP {v} is listed for two replicas"
                ));
            }
        }
    }

    // Kea hands out the VIPs the other services hold.
    let unbound_vip = lb("unbound.externalService");
    let pxe_vip = lb("nico-pxe.externalService");
    let api_vip = lb("nico-api.externalService");
    // The API VIP is planned for every site (`network.serviceVips.api`): its Service has to
    // be rendered and pinned, or the agreement row has nothing to compare and the plan's
    // address serves nothing.
    rules += 1;
    if disabled("nico-api.externalService") {
        problems.push(format!(
            "{core_name}: nico-api.externalService.enabled is omitted or false, so no Service serves network.serviceVips.api"
        ));
    } else if api_vip.is_none() {
        problems.push(format!(
            "{core_name}: nico-api.externalService has no metallb.universe.tf/loadBalancerIPs annotation"
        ));
    }
    // The DHCP relay target and the SSH console are planned for every site as well.
    for (svc, planned, what) in [
        ("nico-dhcp", "dhcp", "the DHCP relay target"),
        ("nico-ssh-console-rs", "sshConsole", "the SSH console"),
    ] {
        rules += 1;
        if disabled(&format!("{svc}.externalService")) {
            problems.push(format!(
                "{core_name}: {svc}.externalService.enabled is omitted or false, so no Service serves network.serviceVips.{planned} ({what})"
            ));
        } else if lb(&format!("{svc}.externalService")).is_none() {
            problems.push(format!(
                "{core_name}: {svc}.externalService has no metallb.universe.tf/loadBalancerIPs annotation"
            ));
        }
    }
    let ntp_vips: Vec<String> = per_pod("nico-ntp").into_iter().flatten().collect();
    // The decision when pinned or implied; else what the Core values say, read as the
    // derived reader reads it: the built-in unbound is in use when its service is on.
    let builtin_unbound = match ctx.decision("recursive-resolver-for-managed-machines") {
        Some(_) => !ctx.decided("recursive-resolver-for-managed-machines", "External DNS"),
        None => {
            core.bool("unbound.enabled") == Some(true)
                && core.bool("unbound.externalService.enabled") == Some(true)
        }
    };
    // The umbrella chart deploys the unbound subchart only with `unbound.enabled: true`
    // (its default is off); a pinned Service of an undeployed chart serves nothing.
    rules += 1;
    if builtin_unbound && core.bool("unbound.enabled") != Some(true) {
        problems.push(format!(
            "{core_name}: unbound.enabled is omitted or false (the umbrella chart's default), so the unbound subchart is not deployed while the resolver is the built-in unbound"
        ));
    }
    // The plan and the files agree on whether unbound serves: a planned VIP with external
    // DNS is stale, none with the built-in resolver leaves it unplanned (the gate defers
    // this to the files while the resolver is unpinned).
    rules += 1;
    match (builtin_unbound, n.service_vips.unbound) {
        (true, None) => problems.push(format!(
            "{core_name}: the resolver is the built-in unbound while network.serviceVips.unbound is absent"
        )),
        (false, Some(ip)) => problems.push(format!(
            "{core_name}: network.serviceVips.unbound {ip} is planned while the resolver is external DNS"
        )),
        _ => {}
    }
    rules += 1;
    if disabled("nico-pxe.externalService") {
        problems.push(format!(
            "{core_name}: nico-pxe.externalService.enabled is omitted or false, so no Service serves the PXE VIP Kea hands out as provisioningServer"
        ));
    } else if pxe_vip.is_none() {
        problems.push(format!(
            "{core_name}: nico-pxe.externalService has no metallb.universe.tf/loadBalancerIPs annotation"
        ));
    }
    // MetalLB serves LoadBalancer Services only; a pinned VIP on another type is never
    // allocated, whatever the annotation says (the charts default the type to LoadBalancer).
    rules += 1;
    for svc in [
        "nico-api",
        "nico-dhcp",
        "nico-pxe",
        "nico-ssh-console-rs",
        "unbound",
        "nico-dns",
        "nico-ntp",
    ] {
        // A Service switched off is not rendered: its type is nobody's problem.
        if disabled(&format!("{svc}.externalService"))
            || (svc == "nico-ntp" && core.bool("nico-ntp.enabled") == Some(false))
        {
            continue;
        }
        // An empty type is the chart's default, LoadBalancer, as an omitted one is.
        if let Some(t) = core.str(&format!("{svc}.externalService.type"))
            && !t.is_empty()
            && t != "LoadBalancer"
        {
            problems.push(format!(
                "{core_name}: {svc}.externalService.type is {t}; MetalLB allocates VIPs to LoadBalancer Services only, so the planned VIP is never served"
            ));
        }
    }
    // The DHCPv6 relay is opt-in; switched on, its Service needs a planned, pinned VIP
    // like the others (the agreement row compares the two when both are stated).
    rules += 1;
    if core.bool("nico-dhcp.dhcp.v6Enabled") == Some(true)
        && core.bool("nico-dhcp.v6ExternalService.enabled") == Some(true)
    {
        if lb("nico-dhcp.v6ExternalService").is_none() {
            problems.push(format!(
                "{core_name}: nico-dhcp.v6ExternalService has no metallb.universe.tf/loadBalancerIPs annotation while dhcp.v6Enabled and v6ExternalService.enabled are true"
            ));
        }
        if n.service_vips.dhcp_v6.is_none() {
            problems.push(format!(
                "{core_name}: dhcp.v6Enabled and v6ExternalService.enabled are true while network.serviceVips.dhcpV6 is absent"
            ));
        }
    } else if n.service_vips.dhcp_v6.is_some() {
        // The other direction: a planned relay VIP has no Service while the relay is off.
        problems.push(format!(
            "{core_name}: network.serviceVips.dhcpV6 is planned while nico-dhcp.dhcp.v6Enabled and v6ExternalService.enabled are not both true, so no relay Service is rendered for it"
        ));
    }
    if builtin_unbound && disabled("unbound.externalService") {
        problems.push(format!(
            "{core_name}: unbound.externalService.enabled is omitted or false while the resolver is the built-in unbound"
        ));
    } else if builtin_unbound && unbound_vip.is_none() {
        problems.push(format!(
            "{core_name}: unbound.externalService has no metallb.universe.tf/loadBalancerIPs annotation"
        ));
    }
    // Without a MetalLB collateral no other row reads the annotations' syntax: one MetalLB
    // would refuse or not read is reported here.
    if m.is_none() {
        let core_values = collaterals::core_values(ctx)?;
        for e in &core_values.vip_errors {
            problems.push(format!(
                "{core_name}: loadBalancerIPs MetalLB would refuse or not read: {e}"
            ));
        }
        for e in &core_values.vip_notes {
            warnings.push(format!(
                "{core_name}: loadBalancerIPs not verified as assignable: {e}"
            ));
        }
    }
    // The Kea configuration the chart renders: with a non-blank `config.keaConfigJsonRaw`
    // the chart writes that JSON verbatim and ignores the structured `config.kea` block,
    // so the hook parameters are then the raw JSON's, under `Dhcp4.hooks-libraries[]
    // .parameters` by the names the chart's helper writes. Kea reads JSON, so the value is
    // parsed as JSON: YAML that is not JSON fails here rather than in Kea.
    // The chart's `if .Values.config.keaConfigJsonRaw` takes a value of any type and
    // then requires a string (`fail` in its configmap template): a truthy value of
    // another type fails the render, where `null`, false, 0, `""` and an empty map or
    // list are falsy and leave the structured block in charge.
    // With `config.enabled: false` the chart renders no ConfigMap and mounts one the
    // operator supplies, which this tool does not read: the raw and structured values left
    // in the file are unused, and the parameters DHCP runs with are not verified.
    let kea_external = core.bool("nico-dhcp.config.enabled") == Some(false);
    if kea_external {
        warnings.push(format!(
            "{core_name}: nico-dhcp.config.enabled is false, so the chart mounts an external Kea ConfigMap this tool does not read: the hook parameters (nameservers, provisioning server, NTP) are not verified"
        ));
    }
    if !kea_external
        && let Some(v) = core.get("nico-dhcp.config.keaConfigJsonRaw")
        && !v.is_string()
        && helm_truthy(v)
    {
        problems.push(format!(
            "{core_name}: nico-dhcp.config.keaConfigJsonRaw is a {} where the chart requires a string, so the chart does not render",
            yaml_kind(v)
        ));
    }
    let raw_kea = core
        .str("nico-dhcp.config.keaConfigJsonRaw")
        .map(str::trim)
        .filter(|s| !s.is_empty() && !kea_external);
    // Kea reads JSON with `//`, `#` and `/* */` comments, which are read past here; a file
    // it includes (`<?include?>`) is not read, so the parameters are then not verified.
    let kea_unverified = kea_external || raw_kea.is_some_and(kea_includes);
    let raw_json: Option<serde_json::Value> = match raw_kea {
        Some(_) if kea_unverified => {
            warnings.push(format!(
                "{core_name}: nico-dhcp.config.keaConfigJsonRaw includes another file (<?include?>), which is not read here, so its hook parameters are not verified"
            ));
            None
        }
        // Kea 2.2 takes a comma after a list's or map's last item with a warning: dropped
        // before the strict parse, so the row refuses only what Kea refuses. A key repeated
        // in one object is refused too: Kea rejects it, where serde_json would keep the
        // last value and compare only that.
        Some(s) => match without_kea_comments(s).map(|t| without_trailing_commas(&t)) {
            Ok(t) => {
                if let Some(key) = json_repeated_key(&t) {
                    problems.push(format!(
                        "{core_name}: nico-dhcp.config.keaConfigJsonRaw repeats the key {key}, which Kea refuses (only its last value would be compared here)"
                    ));
                    None
                } else {
                    match serde_json::from_str::<serde_json::Value>(&t) {
                        Ok(v) => Some(v),
                        Err(e) => {
                            problems.push(format!(
                                "{core_name}: nico-dhcp.config.keaConfigJsonRaw is not JSON ({e}); the chart renders it verbatim"
                            ));
                            None
                        }
                    }
                }
            }
            Err(e) => {
                problems.push(format!(
                    "{core_name}: nico-dhcp.config.keaConfigJsonRaw is not JSON ({e}); the chart renders it verbatim"
                ));
                None
            }
        },
        None => None,
    };
    let kea = |key: &str, raw_key: &str| -> Option<String> {
        if kea_external {
            return None;
        }
        match raw_kea {
            Some(_) => raw_json
                .as_ref()?
                .get("Dhcp4")?
                .get("hooks-libraries")?
                .as_array()?
                .iter()
                // The NICo hook's entry alone, by its library file (the chart's
                // `hookLibraryPath`: libdhcp.so, wherever the image installs it).
                .filter(|h| {
                    h.get("library")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|l| l.rsplit('/').next())
                        == Some("libdhcp.so")
                })
                .find_map(|h| h.get("parameters")?.get(raw_key)?.as_str())
                .map(str::to_string),
            None => core
                .str(&format!("nico-dhcp.config.kea.hookParameters.{key}"))
                .map(str::to_string),
        }
    };
    let kea_name = |key: &str, raw_key: &str| {
        if raw_kea.is_some() {
            format!("nico-dhcp keaConfigJsonRaw hooks-libraries parameter {raw_key}")
        } else {
            format!("nico-dhcp hookParameters.{key}")
        }
    };
    rules += 1;
    let (ns, ns_name) = (
        kea("nameservers", "nico-nameservers"),
        kea_name("nameservers", "nico-nameservers"),
    );
    match (
        ns,
        if builtin_unbound {
            unbound_vip.clone()
        } else {
            Some(n.name_server.to_string())
        },
    ) {
        (Some(got), Some(want)) if canonical(&got) != canonical(&want) => problems.push(format!(
            "{core_name}: {ns_name} {got}, {} is {want}",
            if builtin_unbound {
                "the unbound VIP"
            } else {
                "network.nameServer"
            }
        )),
        (None, _) if !kea_unverified => {
            problems.push(format!("{core_name}: {ns_name} not set"));
        }
        _ => {}
    }
    rules += 1;
    let (ps, ps_name) = (
        kea("provisioningServer", "nico-provisioning-server-ipv4"),
        kea_name("provisioningServer", "nico-provisioning-server-ipv4"),
    );
    match (ps, &pxe_vip) {
        (Some(got), Some(want)) if canonical(&got) != canonical(want) => problems.push(format!(
            "{core_name}: {ps_name} {got}, the nico-pxe VIP is {want}"
        )),
        (None, _) if !kea_unverified => {
            problems.push(format!("{core_name}: {ps_name} not set"));
        }
        _ => {}
    }
    rules += 1;
    let ntp_name = kea_name("ntpServer", "nico-ntpserver");
    match kea("ntpServer", "nico-ntpserver") {
        Some(got) => {
            let mut listed: Vec<String> = got.split(',').map(|s| canonical(s.trim())).collect();
            listed.sort();
            // A dual-stack pin names both addresses in one annotation, as Kea lists them.
            let mut want: Vec<String> = ntp_vips
                .iter()
                .flat_map(|v| v.split(','))
                .map(|v| canonical(v.trim()))
                .collect();
            want.sort();
            if !want.is_empty() && listed != want {
                problems.push(format!(
                    "{core_name}: {ntp_name} {got}, the nico-ntp VIPs are {}",
                    ntp_vips.join(",")
                ));
            }
        }
        // The chart's default is a placeholder, not the VIPs.
        None if !ntp_vips.is_empty() && !kea_unverified => {
            problems.push(format!("{core_name}: {ntp_name} not set"));
        }
        None => {}
    }

    // unbound: forwarders and local data, or off with external DNS.
    if builtin_unbound {
        rules += 1;
        let conf = core
            .str("unbound.localConfig.forwarders\\.conf")
            .map(str::to_string)
            .or_else(|| {
                core.get("unbound.localConfig")
                    .and_then(|c| c.get("forwarders.conf"))
                    .and_then(serde_yaml::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let mut addrs: Vec<String> = forward_addrs(&conf).iter().map(|a| canonical(a)).collect();
        addrs.sort();
        let mut want: Vec<String> = n
            .unbound_forward_addresses
            .iter()
            .map(|a| canonical(&a.to_string()))
            .collect();
        want.sort();
        if addrs.is_empty() {
            warnings.push(format!(
                "{core_name}: unbound forwarders.conf has no forward-addr"
            ));
        } else if !want.is_empty() && addrs != want {
            problems.push(format!(
                "{core_name}: unbound forward-addr {}, unboundForwardAddresses is {}",
                addrs.join(","),
                want.join(",")
            ));
        }
        rules += 1;
        let as_vec = |v: &Option<String>| v.clone().map(|v| vec![v]);
        let expected_local: Vec<(&str, Option<Vec<String>>)> = vec![
            ("carbide-api.forge", as_vec(&api_vip)),
            ("nico-api.forge", as_vec(&api_vip)),
            ("carbide-pxe.forge", as_vec(&pxe_vip)),
            ("nico-pxe.forge", as_vec(&pxe_vip)),
            ("carbide-static-pxe.forge", as_vec(&pxe_vip)),
            ("carbide-ntp.forge", Some(ntp_vips.clone())),
            ("nico-ntp.forge", Some(ntp_vips)),
            ("unbound.forge", as_vec(&unbound_vip)),
        ];
        let local = core
            .get("unbound.localData")
            .and_then(serde_yaml::Value::as_sequence);
        // A conf the chart does not render reaches no unbound: whatever it states is lost.
        rules += 1;
        for key in core
            .get("unbound.localConfig")
            .and_then(serde_yaml::Value::as_mapping)
            .into_iter()
            .flatten()
            .filter_map(|(k, _)| k.as_str())
            .filter(|k| !UNBOUND_RENDERED_CONFS.contains(k))
        {
            problems.push(format!(
                "{core_name}: unbound.localConfig.{key} is not a file the unbound chart renders ({}), so its records reach no resolver",
                UNBOUND_RENDERED_CONFS.join(", ")
            ));
        }
        // The names resolve through the chart's `localData` list, or through raw
        // `local-data:` records in a rendered `localConfig` conf; either carries them.
        let raw = raw_local_data(&core);
        for (name, want) in expected_local {
            // The chart renders every `localData` entry of the name and every raw record,
            // so unbound answers with all of them; the same address twice is one answer.
            let entries: Vec<&serde_yaml::Value> = local
                .into_iter()
                .flatten()
                .filter(|e| {
                    e.get("name")
                        .and_then(serde_yaml::Value::as_str)
                        .is_some_and(|n| n.trim_end_matches('.').eq_ignore_ascii_case(name))
                })
                .collect();
            let raw_addrs = raw
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, a)| a);
            if entries.is_empty() && raw_addrs.is_none() {
                problems.push(format!("{core_name}: unbound localData lacks {name}"));
                continue;
            }
            let mut got: Vec<String> = Vec::new();
            let listed = entries
                .iter()
                .filter_map(|e| e.get("addresses"))
                .filter_map(serde_yaml::Value::as_sequence)
                .flatten()
                .filter_map(|a| a.as_str().map(str::to_string))
                .chain(raw_addrs.into_iter().flatten().cloned());
            for a in listed {
                if !got.iter().any(|g| canonical(g) == canonical(&a)) {
                    got.push(a);
                }
            }
            if got.is_empty() {
                warnings.push(format!(
                    "{core_name}: unbound localData {name} has no addresses"
                ));
                continue;
            }
            if let Some(want) = want {
                let mut got_c: Vec<String> = got.iter().map(|a| canonical(a)).collect();
                let mut want_c: Vec<String> = want.iter().map(|a| canonical(a)).collect();
                got_c.sort();
                want_c.sort();
                if !want_c.is_empty() && got_c != want_c {
                    problems.push(format!(
                        "{core_name}: unbound localData {name} {}, expected {}",
                        got.join(","),
                        want.join(",")
                    ));
                }
            }
        }
    } else {
        rules += 1;
        if core.bool("unbound.externalService.enabled") == Some(true) {
            warnings.push(format!(
                "{core_name}: unbound.externalService.enabled while the resolver is external DNS"
            ));
        }
    }

    // Vault seeds, unless the credential store is Postgres: the decision when pinned or
    // implied, else the TOML's `[secrets] writer`, as the derived reader reads it.
    let postgres_store = match ctx.decision("credential-store") {
        Some(_) => ctx.decided("credential-store", "Postgres envelope-encrypted"),
        None => collaterals::toml_str(&collaterals::core_values(ctx)?.toml, "secrets.writer")
            .is_some_and(|w| w == "postgres"),
    };
    if !postgres_store {
        rules += 1;
        let seeds: Vec<String> = hv
            .get("vault.kvSeeds")
            .and_then(serde_yaml::Value::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(|s| {
                s.get("path")
                    .and_then(serde_yaml::Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        let root = "machines/all_dpus/factory_default/bmc-metadata-items/root";
        if !seeds.iter().any(|s| s == root) {
            problems.push(format!("{}: vault.kvSeeds lacks {root}", hv.name()));
        }
        // The decision when pinned or implied; else the generation the files select, as
        // `config.derived.decisions` reads it.
        let bf4 = match ctx.decision("managed-host-dpu-generation") {
            Some(_) => {
                ctx.decided("managed-host-dpu-generation", "BF4 generic")
                    || ctx.decided("managed-host-dpu-generation", "BF4 Astra")
            }
            // Only what the files settle: a BF4 that is one candidate among others is
            // not known to apply, and `config.derived.decisions` asks for the pin.
            None => {
                crate::derived::derive_one(ctx, "managed-host-dpu-generation")?.is_some_and(|d| {
                    let certain: &[String] = match &d {
                        crate::derived::Derived::Value(v) => v,
                        crate::derived::Derived::Partial { certain, .. } => certain,
                        crate::derived::Derived::Ambiguous(_)
                        | crate::derived::Derived::IfInstalled { .. }
                        | crate::derived::Derived::Invalid(_) => &[],
                    };
                    certain.iter().any(|n| n.starts_with("BF4"))
                })
            }
        };
        if bf4 {
            let bf4 = "machines/all_dpus/factory_default/bmc-metadata-items/bf4";
            if !seeds.iter().any(|s| s == bf4) {
                problems.push(format!(
                    "{}: vault.kvSeeds lacks {bf4} for the BF4 generation",
                    hv.name()
                ));
            }
        }
    }

    // REST group and RMS.
    // Pinned or implied, the decision; else the values themselves say, so the rule only
    // holds a decision to the file, never a guess.
    let cmd = SetupCommand::parse(&ctx.sd.setup);
    // `None`: the command runs setup.sh with a word that cannot be read here, which may
    // skip REST; the rows that need it are then not applied.
    let (rest_ticked, says): (Option<bool>, &str) = match ctx.decision("optional-components") {
        Some(_) => (
            Some(ctx.decided("optional-components", "REST group")),
            "optional-components",
        ),
        None if cmd.runs_setup_sh() => (
            cmd.unexpanded.is_empty().then(|| cmd.installs_rest()),
            "setup.command",
        ),
        None => (
            Some(hv.bool("rest.enabled").unwrap_or(true)),
            "optional-components",
        ),
    };
    rules += 1;
    match (hv.bool("rest.enabled"), rest_ticked) {
        (Some(enabled), Some(ticked)) if enabled != ticked => problems.push(format!(
            "{}: rest.enabled {enabled}, {says} says {}",
            hv.name(),
            if ticked { "REST group" } else { "no REST group" }
        )),
        (Some(enabled), None) => warnings.push(format!(
            "{}: rest.enabled {enabled} is not held to setup.command, whose `{}` cannot be read here and may skip REST",
            hv.name(),
            cmd.unexpanded.join(" ")
        )),
        _ => {}
    }
    // setup.sh waits two minutes for the REST database credentials (`nico-rest-pg-creds`)
    // whenever it installs REST, then stops. The chart syncs them from the in-cluster
    // Postgres through External Secrets only with `externalSecrets.enabled`,
    // `postgresql.enabled` and `rest.enabled` all true. With an external Postgres
    // (`postgresql.enabled: false`) the operator creates the secret, as the helm-prereqs
    // README's external PostgreSQL section describes: not verified here.
    rules += 1;
    if hv.bool("rest.enabled") != Some(false) && rest_ticked != Some(false) {
        match (
            hv.bool("postgresql.enabled") == Some(false),
            hv.bool("externalSecrets.enabled") == Some(false),
        ) {
            (true, _) => warnings.push(format!(
                "{}: postgresql.enabled false while REST is installed: the REST database credentials (nico-rest-pg-creds in nico-rest) are the operator's to create before setup.sh, as the helm-prereqs README's external PostgreSQL section describes; not verified here",
                hv.name()
            )),
            // Whether REST is installed is settled by the components pin or a readable
            // command; a word not readable here may skip REST, so the case is then reported
            // as not verified, as the `rest.enabled` row above does.
            (false, true) if rest_ticked.is_some() => problems.push(format!(
                "{}: externalSecrets.enabled false while REST is installed with the in-cluster Postgres; the chart syncs the REST database credentials (nico-rest-pg-creds) through External Secrets only, and setup.sh stops after waiting 120 s for them",
                hv.name()
            )),
            (false, true) => warnings.push(format!(
                "{}: externalSecrets.enabled false while rest.enabled is not false; the REST database credentials (nico-rest-pg-creds) would never be synced if setup.sh installs REST, which its `{}` (not readable here) may skip; not verified",
                hv.name(),
                cmd.unexpanded.join(" ")
            )),
            (false, false) => {}
        }
    }
    // `rms.enabled` deploys the in-cluster RMS: the `rms` decision when pinned or implied
    // (an external RMS sits in the components without being installed here), else the
    // components pin, else the command when it runs setup.sh. One ticking RMS says it is in
    // use, not where: unless the command settles it, Core may name an external RMS
    // (`rms.apiUrl`) with `rms.enabled: false`, as the derived readers read it, so the
    // location stays open and the rule is not applied.
    let command_decides = cmd.runs_setup_sh() && cmd.unexpanded.is_empty();
    let (in_cluster_rms, rms_says) = match ctx.decision("rms") {
        Some(_) => (Some(ctx.decided("rms", "In-cluster nv-rms")), "rms"),
        None => match ctx.decision("optional-components") {
            Some(_) if ctx.decided("optional-components", "RMS") && !command_decides => (None, ""),
            Some(_) => (
                Some(ctx.decided("optional-components", "RMS")),
                "optional-components",
            ),
            None if cmd.runs_setup_sh() => (Some(cmd.installs_rms()), "setup.command"),
            None => (None, ""),
        },
    };
    if let Some(expected) = in_cluster_rms {
        rules += 1;
        match hv.bool("rms.enabled") {
            Some(false) if expected => problems.push(format!(
                "{}: rms.enabled false, {rms_says} says in-cluster RMS, whose install needs the database and credentials it provisions",
                hv.name()
            )),
            // `rms.enabled: true` beside `--skip-rms` keeps an existing release's
            // prerequisites, as the values file documents; where no release exists it
            // provisions them for nothing.
            Some(true) if !expected => warnings.push(format!(
                "{}: rms.enabled true provisions RMS prerequisites while {rms_says} says no in-cluster RMS; right only to retain an existing release",
                hv.name()
            )),
            _ => {}
        }
    }
    let mut skipped = Vec::new();
    if rest_ticked.is_none() {
        skipped.push("REST rows (a word of setup.command cannot be read)");
    }
    if rest_ticked == Some(true) {
        // Read only when their rows apply, so a REST file a site does not deploy cannot
        // stop the other rows.
        let rest = collaterals::rest_values(ctx)?;
        let agent = collaterals::site_agent_values(ctx)?;
        rules += 1;
        let kc = rest.bool("nico-rest-api.config.keycloak.enabled");
        if ctx.decided("rest-api-auth", "Generic OIDC issuers") && kc != Some(false) {
            problems.push(format!(
                "{}: keycloak.enabled {kc:?}, rest-api-auth is Generic OIDC issuers",
                rest.name()
            ));
        }
        if (ctx.decided("rest-api-auth", "Bundled dev Keycloak")
            || ctx.decided("rest-api-auth", "Your own Keycloak"))
            && kc == Some(false)
        {
            problems.push(format!(
                "{}: keycloak.enabled false, rest-api-auth needs Keycloak",
                rest.name()
            ));
        }
        rules += 1;
        // The agent reads `CORE_GRPC_ADDRESS` and falls back to `CARBIDE_ADDRESS`, in
        // every release v2.0.x included; `NICO_ADDRESS`, which the v2.0.x values files set
        // beside `CARBIDE_ADDRESS`, is read by none. The first one set is the address it
        // will use.
        const AGENT_ADDRESS_KEYS: [&str; 2] = ["CORE_GRPC_ADDRESS", "CARBIDE_ADDRESS"];
        let address = AGENT_ADDRESS_KEYS
            .iter()
            .find_map(|k| agent.str(&format!("envConfig.{k}")).map(|a| (*k, a)));
        // The endpoint's host: `nico-api`, or `nico-api.<namespace>...`; a scheme and a
        // port around it are allowed, a different host that merely contains the name is not.
        let host_is_nico_api = |a: &str| {
            let rest = a.split_once("://").map_or(a, |(_, r)| r);
            let host = rest.split([':', '/']).next().unwrap_or_default();
            host == "nico-api" || host.starts_with("nico-api.")
        };
        match address {
            Some((_, a)) if host_is_nico_api(a) => {}
            Some((k, a)) => {
                problems.push(format!("{}: {k} {a} does not name nico-api", agent.name()))
            }
            None if agent.str("envConfig.NICO_ADDRESS").is_some() => problems.push(format!(
                "{}: NICO_ADDRESS is set but no site-agent release reads it; set CORE_GRPC_ADDRESS (CARBIDE_ADDRESS is its fallback)",
                agent.name()
            )),
            None => problems.push(format!(
                "{}: neither CORE_GRPC_ADDRESS nor CARBIDE_ADDRESS set",
                agent.name()
            )),
        }
    } else {
        skipped.push("REST rows");
    }

    // Root CA.
    if ctx.decision("root-ca").is_some() {
        rules += 1;
        let create = hv.bool("certManager.siteRoot.create").unwrap_or(true);
        if create != ctx.decided("root-ca", "Self-signed by setup.sh") {
            problems.push(format!(
                "{}: certManager.siteRoot.create {create}, root-ca decided otherwise",
                hv.name()
            ));
        }
    }

    let mut observed = format!("{rules} rules across 5 files");
    if !skipped.is_empty() {
        observed.push_str(&format!("; skipped {}", skipped.join(", ")));
    }
    if !problems.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{observed}; {}", problems.join("; ")),
            fix: "edit the key named in the file named".to_string(),
        });
    }
    if !warnings.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{observed}; {}", warnings.join("; ")),
            fix: "fill the placeholder the chart ships with".to_string(),
        });
    }
    Ok(Outcome::Pass(format!("{observed}, all hold")))
}

/// The derived register entries, read from the files, against what is pinned or implied.
fn derived_decisions(ctx: &Ctx) -> eyre::Result<Outcome> {
    let values = crate::derived::derive_all(ctx)?;
    let mut problems: Vec<String> = Vec::new();
    let mut ambiguous: Vec<String> = Vec::new();
    let mut compared = 0;
    for (id, d) in &values {
        // An entry the gate read from `setup.command` is not a pin: the reader reads the
        // same command plus the files and variables (`NICO_SERVICEMONITORS` for
        // observability), so its answer is the finer one and an open answer asks for a pin.
        let effective = if ctx
            .decisions
            .implied_by
            .get(id)
            .is_some_and(|by| by == "setup.command")
        {
            None
        } else {
            ctx.decision(id)
        };
        compare_derived(
            ctx,
            id,
            d,
            effective,
            &mut problems,
            &mut ambiguous,
            &mut compared,
        );
    }
    let observed = format!("{} derived, {compared} pinned or implied", values.len());
    if !problems.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{observed}; {}", problems.join("; ")),
            fix: "drop the pin under decisions, or change the file it disagrees with".to_string(),
        });
    }
    if !ambiguous.is_empty() {
        return Ok(Outcome::Warn {
            observed: format!("{observed}; ambiguous: {}", ambiguous.join("; ")),
            fix: "pin the entry under decisions".to_string(),
        });
    }
    Ok(Outcome::Pass(format!("{observed}, all agree")))
}

/// One derived entry against its pin, into `problems` (a contradiction), `ambiguous`
/// (open, no pin) or `compared`.
fn compare_derived(
    ctx: &Ctx,
    id: &str,
    d: &crate::derived::Derived,
    effective: Option<&[String]>,
    problems: &mut Vec<String>,
    ambiguous: &mut Vec<String>,
    compared: &mut usize,
) {
    use crate::derived::Derived;
    match d {
        // A pin consistent with either alternative stands; one that fits neither is held
        // to both.
        Derived::IfInstalled {
            installed,
            otherwise,
        } => match effective {
            None => ambiguous.push(format!("{id}: {}", d.text())),
            Some(pinned) => {
                *compared += 1;
                let fits = |alt: &Derived| {
                    let (mut p, mut a, mut c) = (Vec::new(), Vec::new(), 0);
                    compare_derived(ctx, id, alt, effective, &mut p, &mut a, &mut c);
                    p.is_empty()
                };
                if !fits(installed) && !fits(otherwise) {
                    problems.push(format!(
                        "{id}: pinned {}, files say {}",
                        pinned.join(" + "),
                        d.text()
                    ));
                }
            }
        },
        Derived::Ambiguous(options) => match effective {
            None => ambiguous.push(format!("{id}: {}", options.join(" | "))),
            Some(pinned) => {
                *compared += 1;
                let outside: Vec<&String> =
                    pinned.iter().filter(|p| !options.contains(p)).collect();
                if !outside.is_empty() {
                    problems.push(format!(
                        "{id}: pinned {}, files say one of {}",
                        pinned.join(" + "),
                        options.join(" | ")
                    ));
                }
            }
        },
        Derived::Partial {
            certain,
            candidates,
        } => match effective {
            None => ambiguous.push(format!(
                "{id}: {}, and perhaps {}",
                if certain.is_empty() {
                    "none".to_string()
                } else {
                    certain.join(" + ")
                },
                candidates.join(" | ")
            )),
            Some(pinned) => {
                *compared += 1;
                let lacking = certain.iter().any(|c| !pinned.contains(c));
                let outside = pinned
                    .iter()
                    .any(|p| !certain.contains(p) && !candidates.contains(p));
                if lacking || outside {
                    problems.push(format!(
                        "{id}: pinned {}, files select {} and leave open {}",
                        if pinned.is_empty() {
                            "none".to_string()
                        } else {
                            pinned.join(" + ")
                        },
                        if certain.is_empty() {
                            "none".to_string()
                        } else {
                            certain.join(" + ")
                        },
                        candidates.join(" | ")
                    ));
                }
            }
        },
        // Not a configuration either option describes: a mistake, pinned or not.
        Derived::Invalid(reason) => {
            *compared += 1;
            problems.push(format!("{id}: {reason}"));
        }
        Derived::Value(files_say) => {
            if let Some(pinned) = effective {
                *compared += 1;
                let mut a: Vec<String> = pinned.to_vec();
                let mut b = files_say.clone();
                a.sort();
                b.sort();
                if a != b {
                    let how = if ctx.decisions.implied_by.contains_key(id) {
                        "implied"
                    } else {
                        "pinned"
                    };
                    problems.push(format!(
                        "{id}: {how} {}, files say {}",
                        if a.is_empty() {
                            "none".to_string()
                        } else {
                            a.join(" + ")
                        },
                        if b.is_empty() {
                            "none".to_string()
                        } else {
                            b.join(" + ")
                        }
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod rules_tests {
    /// A dual-stack nico-ntp pin names both addresses in one annotation; Kea's `ntpServer`
    /// lists them one by one, and the two agree.
    #[test]
    fn a_dual_stack_ntp_pin_matches_the_kea_ntp_servers_listed_per_address() {
        use super::*;
        use crate::fixture::{Example, observed};
        let core = "helm-prereqs/values/nico-core.yaml";
        let ex = Example::new();
        ex.splice(
            core,
            "    perPodAnnotations:\n      - metallb.universe.tf/loadBalancerIPs: 10.10.126.199\n",
            "    ipFamilyPolicy: RequireDualStack\n    ipFamilies: [IPv4, IPv6]\n    perPodAnnotations:\n      - metallb.universe.tf/loadBalancerIPs: 10.10.126.199,2001:db8::123\n",
        );
        ex.splice(
            core,
            "ntpServer: 10.10.126.199,10.10.126.200,10.10.126.201",
            "ntpServer: 10.10.126.199,2001:db8::123,10.10.126.200,10.10.126.201",
        );
        let o = ex.run(helm_prereqs_rules);
        let obs = observed(&o);
        assert!(!obs.contains("the nico-ntp VIPs are"), "observed `{obs}`");
        ex.splice(
            core,
            "ntpServer: 10.10.126.199,2001:db8::123,10.10.126.200,10.10.126.201",
            "ntpServer: 10.10.126.199,10.10.126.200,10.10.126.201",
        );
        let o = ex.run(helm_prereqs_rules);
        let obs = observed(&o);
        assert!(obs.contains("the nico-ntp VIPs are"), "observed `{obs}`");
    }
    use super::*;
    use crate::fixture::{Example, observed};

    const CORE: &str = "helm-prereqs/values/nico-core.yaml";
    const PREREQS: &str = "helm-prereqs/values.yaml";

    struct Case {
        name: &'static str,
        splices: &'static [(&'static str, &'static str, &'static str)],
        want: fn(&Outcome) -> bool,
        observed_has: &'static [&'static str],
    }

    fn run_cases(check: fn(&Ctx) -> eyre::Result<Outcome>, cases: &[Case]) {
        for c in cases {
            let ex = Example::new();
            for (file, from, to) in c.splices {
                ex.splice(file, from, to);
            }
            let o = ex.run(check);
            assert!((c.want)(&o), "{}: got {o:?}", c.name);
            let obs = observed(&o);
            for want in c.observed_has {
                assert!(
                    obs.contains(want),
                    "{}: observed `{obs}` lacks `{want}`",
                    c.name
                );
            }
        }
    }

    /// The admin check reads the TOML's reservation once the Core values load.
    #[test]
    fn the_toml_reservation_counts_against_admin_capacity() {
        let ex = Example::new();
        ex.splice(CORE, "reserve_first = 5", "reserve_first = 130");
        let o = ex.run(admin_segment);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. } if observed.contains("125 usable addresses for 128 hosts")),
            "{o:?}"
        );
    }

    /// `10.10.250.128/25` as its thirty-two `/30` pieces, quoted and comma-joined.
    /// A `hostinband` segment spliced in before `[firmware_global]`, for the HostInband kinds.
    const HOSTINBAND_SEGMENT: &str = "      [networks.hostinband1]\n      type = \"hostinband\"\n      prefix = \"10.10.74.0/24\"\n      gateway = \"10.10.74.1\"\n      mtu = 9000\n      reserve_first = 2\n\n      [firmware_global]\n";
    const QUARTERS_OF_250_128: &str = "\"10.10.250.128/30\", \"10.10.250.132/30\", \"10.10.250.136/30\", \"10.10.250.140/30\", \"10.10.250.144/30\", \"10.10.250.148/30\", \"10.10.250.152/30\", \"10.10.250.156/30\", \"10.10.250.160/30\", \"10.10.250.164/30\", \"10.10.250.168/30\", \"10.10.250.172/30\", \"10.10.250.176/30\", \"10.10.250.180/30\", \"10.10.250.184/30\", \"10.10.250.188/30\", \"10.10.250.192/30\", \"10.10.250.196/30\", \"10.10.250.200/30\", \"10.10.250.204/30\", \"10.10.250.208/30\", \"10.10.250.212/30\", \"10.10.250.216/30\", \"10.10.250.220/30\", \"10.10.250.224/30\", \"10.10.250.228/30\", \"10.10.250.232/30\", \"10.10.250.236/30\", \"10.10.250.240/30\", \"10.10.250.244/30\", \"10.10.250.248/30\", \"10.10.250.252/30\"";

    #[test]
    fn toml_outcomes() {
        run_cases(
            toml_rules,
            &[
                Case {
                    name: "the site-controller target imported with the CP-DPU yaml's routes ASN passes on a split-ASN site",
                    splices: &[
                        (
                            "control-plane-dpu/site.yaml",
                            "siteControllerRoutesAsn: 65034",
                            "siteControllerRoutesAsn: 65099",
                        ),
                        (
                            CORE,
                            "{ asn = 65034, vni = 50100 }",
                            "{ asn = 65099, vni = 50100 }",
                        ),
                        (
                            CORE,
                            "{ asn = 65034, vni = 50100 }",
                            "{ asn = 65099, vni = 50100 }",
                        ),
                        (
                            CORE,
                            "{ asn = 65034, vni = 50100 }",
                            "{ asn = 65099, vni = 50100 }",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "another target imported with the routes ASN still fails against the datacenter ASN",
                    splices: &[
                        (
                            "control-plane-dpu/site.yaml",
                            "siteControllerRoutesAsn: 65034",
                            "siteControllerRoutesAsn: 65099",
                        ),
                        (
                            CORE,
                            "{ asn = 65034, vni = 101 }",
                            "{ asn = 65099, vni = 101 }",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["route_target_imports asn 65099, datacenterAsn is 65034"],
                },
                Case {
                    name: "a deny prefix listed as its halves covers the segment",
                    splices: &[(
                        CORE,
                        "\"10.10.250.128/25\"",
                        "\"10.10.250.128/26\", \"10.10.250.192/26\"",
                    )],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "a KMS active provider that no table defines fails",
                    splices: &[(
                        CORE,
                        "      [secrets]\n      backends = [\"vault\"]\n      writer = \"vault\"\n",
                        "      [secrets]\n      backends = [\"vault\"]\n      writer = \"vault\"\n      [secrets.kms]\n      active = \"typo\"\n      [secrets.kms.providers.site]\n      type = \"integrated\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[secrets.kms] active typo names no [secrets.kms.providers.*] table",
                    ],
                },
                Case {
                    name: "a plaintext listen mode warns",
                    splices: &[(
                        CORE,
                        "      sitename = \"site1\"\n",
                        "      sitename = \"site1\"\n      listen_mode = \"plaintext_http2\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &["listen_mode plaintext_http2: the admin API is unencrypted"],
                },
                Case {
                    name: "an rms component-manager role without a vendor in the rack profile fails",
                    splices: &[(
                        CORE,
                        "      [dpf]\n      enabled = true\n",
                        "      [component_manager]\n      compute_tray_backend = \"core\"\n      nv_switch_backend = \"core\"\n\n      [rack_profiles.NVL72]\n      product_family = \"gb200\"\n\n      [dpf]\n      enabled = true\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[component_manager] power_shelf_backend rms with no [rack_profiles.*.rack_capabilities.power_shelf] vendor",
                    ],
                },
                Case {
                    name: "the supported family and the role's vendor on different profiles fail",
                    splices: &[(
                        CORE,
                        "      [dpf]\n      enabled = true\n",
                        "      [component_manager]\n      compute_tray_backend = \"core\"\n      nv_switch_backend = \"core\"\n\n      [rack_profiles.NVL72]\n      product_family = \"gb200\"\n\n      [rack_profiles.OTHER]\n      product_family = \"gb100\"\n\n      [rack_profiles.OTHER.rack_capabilities.power_shelf]\n      vendor = \"acme\"\n\n      [dpf]\n      enabled = true\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[component_manager] power_shelf_backend rms: no [rack_profiles.*] of product_family gb200 or gb300 states a [rack_capabilities.power_shelf] vendor",
                    ],
                },
                Case {
                    name: "an nsm component-manager role without the NSM URL fails",
                    splices: &[(
                        CORE,
                        "      [dpf]\n      enabled = true\n",
                        "      [component_manager]\n      compute_tray_backend = \"core\"\n      nv_switch_backend = \"nsm\"\n      power_shelf_backend = \"psm\"\n\n      [dpf]\n      enabled = true\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[component_manager] nv_switch_backend nsm with no [component_manager.nsm] url",
                    ],
                },
                Case {
                    name: "a default tenant routing profile the TOML does not define fails",
                    splices: &[(
                        CORE,
                        "      sitename = \"site1\"\n",
                        "      sitename = \"site1\"\n      default_tenant_routing_profile_type = \"GOLD\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "default_tenant_routing_profile_type GOLD names no [fnn.routing_profiles.*] table",
                    ],
                },
                Case {
                    name: "UFM ticked without a fabric in ib_fabrics fails",
                    splices: &[(
                        "site-def.yaml",
                        "  optional-components: [REST group]",
                        "  optional-components: [REST group, UFM]",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["[ib_fabrics] has no fabric while UFM is ticked"],
                },
                Case {
                    name: "a present enable_route_servers that is not a boolean fails",
                    splices: &[(
                        CORE,
                        "enable_route_servers = false",
                        "enable_route_servers = \"false\"",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["enable_route_servers is not a boolean"],
                },
                Case {
                    name: "a malformed VIP annotation does not hide the TOML's own fault",
                    splices: &[
                        (
                            CORE,
                            "enable_route_servers = false",
                            "enable_route_servers = \"false\"",
                        ),
                        (
                            CORE,
                            "loadBalancerIPs: 10.10.126.194",
                            "loadBalancerIPs: not-an-ip",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["enable_route_servers is not a boolean"],
                },
                Case {
                    name: "a deny prefix listed as many small pieces still covers the segment",
                    splices: &[(CORE, "\"10.10.250.128/25\"", QUARTERS_OF_250_128)],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "a second control-plane OOB segment the deny prefixes lack fails naming it",
                    splices: &[(
                        "site-def.yaml",
                        "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }]",
                        "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }, { prefix: 10.10.249.48/28, gateway: 10.10.249.62, mtu: 1500 }]",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "deny_prefixes lacks the controlPlaneOob[10.10.249.48/28] prefix 10.10.249.48/28",
                    ],
                },
                Case {
                    name: "a second control-plane OOB segment the deny prefixes cover passes",
                    splices: &[
                        (
                            "site-def.yaml",
                            "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }]",
                            "controlPlaneOob: [{ prefix: 10.10.248.48/28, gateway: 10.10.248.62, mtu: 1500 }, { prefix: 10.10.249.48/28, gateway: 10.10.249.62, mtu: 1500 }]",
                        ),
                        (
                            CORE,
                            "\"10.10.248.48/28\"",
                            "\"10.10.248.48/28\", \"10.10.249.48/28\"",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "one half of a deny prefix does not cover the segment",
                    splices: &[(CORE, "\"10.10.250.128/25\"", "\"10.10.250.128/26\"")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["deny_prefixes lacks the managedHostBmc"],
                },
                Case {
                    name: "siteConfig.enabled false leaves the TOML undeployed and fails",
                    splices: &[(
                        CORE,
                        "  siteConfig:\n    enabled: true\n",
                        "  siteConfig:\n    enabled: false\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "siteConfig.enabled is false, so the NICo TOML is not deployed",
                    ],
                },
                Case {
                    name: "siteConfig.enabled null drops the key in Helm, so the TOML is undeployed too",
                    splices: &[(
                        CORE,
                        "  siteConfig:\n    enabled: true\n",
                        "  siteConfig:\n    enabled: null\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["siteConfig.enabled is null"],
                },
                Case {
                    name: "an admin plus zero-DPU fleet keeps dpu_policy manage site-wide and warns that the per-host ignore is not verified",
                    splices: &[
                        (
                            "site-def.yaml",
                            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
                            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment, Zero-DPU hosts]",
                        ),
                        (CORE, "      [firmware_global]\n", HOSTINBAND_SEGMENT),
                    ],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &[
                        "[site_explorer] dpu_policy manage applies site-wide; Zero-DPU hosts need dpu_policy ignore per host in the expected machines, which is not verified here",
                    ],
                },
                Case {
                    name: "a mixed fleet with site-wide nic fails for the hosts booting through the DPU",
                    splices: &[
                        (
                            "site-def.yaml",
                            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
                            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment, DPU hosts NICo flips to NIC mode]",
                        ),
                        (CORE, "      [firmware_global]\n", HOSTINBAND_SEGMENT),
                        (CORE, "dpu_policy = \"manage\"", "dpu_policy = \"nic\""),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[site_explorer] dpu_policy nic would apply to the hosts booting through the DPU, which need manage; set the other kinds per host instead",
                    ],
                },
                Case {
                    name: "a NIC-mode plus zero-DPU fleet states one policy site-wide and the other per host",
                    splices: &[
                        (
                            "site-def.yaml",
                            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
                            "managed-host-boot-paths: [DPU hosts NICo flips to NIC mode, Zero-DPU hosts]",
                        ),
                        (CORE, "      [firmware_global]\n", HOSTINBAND_SEGMENT),
                        (CORE, "dpu_policy = \"manage\"", "dpu_policy = \"nic\""),
                    ],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &[
                        "[site_explorer] dpu_policy nic applies site-wide; Zero-DPU hosts need dpu_policy ignore per host in the expected machines",
                    ],
                },
                Case {
                    name: "at v2.0.10 dpu_policy is a key Core does not read",
                    splices: &[(
                        "site-def.yaml",
                        "infraController: v2026.10.15",
                        "infraController: v2.0.10",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[site_explorer] dpu_policy is not a key Core v2.0.10 reads (it reads dpu_mode); the policy would be ignored and every host left managed",
                    ],
                },
                Case {
                    name: "at v2.0.10 dpu_mode nic_mode would apply to the hosts booting through the DPU",
                    splices: &[
                        (
                            "site-def.yaml",
                            "infraController: v2026.10.15",
                            "infraController: v2.0.10",
                        ),
                        (CORE, "dpu_policy = \"manage\"", "dpu_mode = \"nic_mode\""),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[site_explorer] dpu_mode nic_mode would apply to the hosts booting through the DPU, which need dpu_mode; set the",
                    ],
                },
                Case {
                    name: "at v2.0.10 dpu_mode dpu_mode is the managed default",
                    splices: &[
                        (
                            "site-def.yaml",
                            "infraController: v2026.10.15",
                            "infraController: v2.0.10",
                        ),
                        (CORE, "dpu_policy = \"manage\"", "dpu_mode = \"dpu_mode\""),
                    ],
                    want: |o| !observed(o).contains("[site_explorer]"),
                    observed_has: &[],
                },
                Case {
                    name: "at v2.0.10 a dpu_policy spelling under dpu_mode is one that release does not read",
                    splices: &[
                        (
                            "site-def.yaml",
                            "infraController: v2026.10.15",
                            "infraController: v2.0.10",
                        ),
                        (CORE, "dpu_policy = \"manage\"", "dpu_mode = \"manage\""),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[site_explorer] dpu_mode manage is not one Core v2.0.10 reads (dpu_mode, nic_mode, no_dpu)",
                    ],
                },
                Case {
                    name: "dpu_policy and dpu_mode both set fail",
                    splices: &[(
                        CORE,
                        "dpu_policy = \"manage\"",
                        "dpu_policy = \"manage\"\n      dpu_mode = \"dpu_mode\"",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[site_explorer] dpu_policy and dpu_mode both set; Core reads one key (dpu_policy, dpu_mode as its alias)",
                    ],
                },
                Case {
                    name: "a dpu_policy Core does not read fails",
                    splices: &[(CORE, "dpu_policy = \"manage\"", "dpu_policy = \"typo\"")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[site_explorer] dpu_policy typo is not one Core reads (manage, nic, ignore, dpu_mode, nic_mode, no_dpu, use_as_nic)",
                    ],
                },
                Case {
                    name: "a NIC-only fleet states nic site-wide",
                    splices: &[
                        (
                            "site-def.yaml",
                            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
                            "managed-host-boot-paths: [DPU hosts NICo flips to NIC mode]",
                        ),
                        (CORE, "      [firmware_global]\n", HOSTINBAND_SEGMENT),
                        (CORE, "dpu_policy = \"manage\"", "dpu_policy = \"nic\""),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "a NIC-only fleet left at manage warns that the per-host nic is not verified",
                    splices: &[
                        (
                            "site-def.yaml",
                            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
                            "managed-host-boot-paths: [DPU hosts NICo flips to NIC mode]",
                        ),
                        (CORE, "      [firmware_global]\n", HOSTINBAND_SEGMENT),
                    ],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &[
                        "the hosts whose DPUs serve as NICs need dpu_policy nic per host in the expected machines, which is not verified here",
                    ],
                },
                Case {
                    name: "a HostInband kind without a hostinband segment fails naming the type",
                    splices: &[(
                        "site-def.yaml",
                        "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
                        "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment, Zero-DPU hosts]",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "no [networks.*] with type = \"hostinband\" for the hosts booting on HostInband",
                    ],
                },
                Case {
                    name: "hosts booting from an onboard NIC keep their DPU managed",
                    splices: &[
                        (
                            "site-def.yaml",
                            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
                            "managed-host-boot-paths: [DPU hosts booting from an onboard NIC]",
                        ),
                        (CORE, "      [firmware_global]\n", HOSTINBAND_SEGMENT),
                    ],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["rules hold"],
                },
                Case {
                    name: "a present attestation_enabled that is not a boolean fails",
                    splices: &[(
                        CORE,
                        "attestation_enabled = false",
                        "attestation_enabled = \"false\"",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["attestation_enabled is not a boolean"],
                },
                Case {
                    name: "the fixture passes",
                    splices: &[],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["nico-core.yaml: TOML parses"],
                },
                Case {
                    name: "a broken table fails with the parser's line",
                    splices: &[(CORE, "      [site_explorer]\n", "      [site_explorer\n")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["the NICo TOML does not parse"],
                },
                Case {
                    name: "dpu_policy against the host kinds fails naming both",
                    splices: &[(CORE, "dpu_policy = \"manage\"", "dpu_policy = \"nic\"")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "[site_explorer] dpu_policy nic would apply to the hosts booting through the DPU, which need manage; set the exceptions per host instead",
                    ],
                },
                Case {
                    name: "a segment MTU above pathMtu fails",
                    splices: &[(
                        CORE,
                        "      prefix = \"10.10.72.0/23\"\n      gateway = \"10.10.72.1\"\n      mtu = 9000",
                        "      prefix = \"10.10.72.0/23\"\n      gateway = \"10.10.72.1\"\n      mtu = 9216",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["[networks.rack1] mtu 9216 exceeds pathMtu 9000"],
                },
                Case {
                    name: "attestation on with the TPM not required fails on the TOML's own values, pinned or not",
                    splices: &[(
                        CORE,
                        "      attestation_enabled = false\n",
                        "      attestation_enabled = true\n      tpm_required = false\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "attestation_enabled true with tpm_required false: attestation reads the TPM",
                    ],
                },
                Case {
                    name: "a listen_mode spelling Core does not read warns that TLS applies",
                    splices: &[(
                        CORE,
                        "      sitename = \"site1\"\n",
                        "      sitename = \"site1\"\n      listen_mode = \"PLAINTEXT_HTTP2\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &[
                        "listen_mode PLAINTEXT_HTTP2 is not a value Core reads (tls, plaintext_http1, plaintext_http2); Core listens with TLS",
                    ],
                },
                Case {
                    name: "the deprecated anycast key warns",
                    splices: &[(
                        CORE,
                        "      route_servers = []\n",
                        "      route_servers = []\n      anycast_site_prefixes = []\n",
                    )],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &["anycast_site_prefixes is deprecated"],
                },
                Case {
                    name: "a BMC prefix dropped from deny_prefixes fails",
                    splices: &[(CORE, ", \"10.10.250.128/25\"]", "]")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "deny_prefixes lacks the managedHostBmc dc1-m02-ipmitor-01 prefix 10.10.250.128/25",
                    ],
                },
            ],
        );
    }

    /// A placeholder values file passes `collaterals.present` but cannot be checked: the
    /// loader names it instead of failing every rule about its keys.
    /// A HostInband segment's Core table keeps `reserve_first` addresses back, as the admin
    /// table does: 64 less 20 reserved less the broadcast address is 43.
    #[test]
    fn a_host_inband_reservation_counts_against_capacity() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "prefix: 10.10.72.0/23, gateway: 10.10.72.1",
            "prefix: 10.10.72.0/26, gateway: 10.10.72.1",
        );
        ex.splice(
            "site-def.yaml",
            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
            "managed-host-boot-paths: [Zero-DPU hosts]",
        );
        ex.splice(
            CORE,
            "      reserve_first = 2\n",
            "      reserve_first = 2\n\n      [networks.inband]\n      type = \"hostinband\"\n      prefix = \"10.10.72.0/26\"\n      gateway = \"10.10.72.1\"\n      mtu = 9000\n      reserve_first = 20\n",
        );
        let o = ex.run(pools);
        assert!(
            matches!(o, Outcome::Fail { .. })
                && observed(&o).contains("hostInband segments: 43 for 128 hosts"),
            "{o:?}"
        );
    }

    #[test]
    fn an_empty_values_file_is_named_not_checked() {
        let ex = Example::new();
        std::fs::write(ex.path(PREREQS), "").expect("the copy is writable");
        let err = ex
            .try_run(helm_prereqs_rules)
            .expect_err("an empty file is an error");
        assert!(
            format!("{err:#}").contains("values.yaml is empty"),
            "{err:#}"
        );
    }

    #[test]
    fn helm_prereqs_outcomes() {
        run_cases(
            helm_prereqs_rules,
            &[
                Case {
                    name: "the fixture passes",
                    splices: &[],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["rules across 5 files, all hold"],
                },
                Case {
                    name: "Kea's provisioning server off the PXE VIP fails naming both",
                    splices: &[(
                        CORE,
                        "provisioningServer: 10.10.126.197",
                        "provisioningServer: 10.10.126.190",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "provisioningServer 10.10.126.190, the nico-pxe VIP is 10.10.126.197",
                    ],
                },
                Case {
                    name: "a Postgres writer in the TOML lifts the Vault seed rule when nothing pins the store",
                    splices: &[
                        (CORE, "writer = \"vault\"", "writer = \"postgres\""),
                        (
                            PREREQS,
                            "    - path: \"machines/all_dpus/factory_default/bmc-metadata-items/root\"\n      data:\n        UsernamePassword:\n          username: \"root\"\n          password: \"0penBmc\"\n",
                            "",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "an empty per-pod annotation is a placeholder that leaves its replica unpinned",
                    splices: &[(
                        CORE,
                        "      - metallb.universe.tf/loadBalancerIPs: 10.10.126.201\n",
                        "      - metallb.universe.tf/loadBalancerIPs: \"\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-ntp per-pod entry 2 pins no VIP, so replica 2 takes any address",
                    ],
                },
                Case {
                    name: "postgresql.enabled false lifts the database-host rule when nothing pins the store",
                    splices: &[
                        (
                            PREREQS,
                            "postgresql:\n  enabled: true\n",
                            "postgresql:\n  enabled: false\n",
                        ),
                        (
                            PREREQS,
                            "host: \"nico-pg-cluster",
                            "host: \"other-pg-cluster",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "an unbound service switched off reads as external DNS when nothing pins it",
                    splices: &[
                        (
                            CORE,
                            "unbound:\n  enabled: true\n  externalService:\n    enabled: true\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.10.126.202\n",
                            "unbound:\n  externalService:\n    enabled: false\n",
                        ),
                        (
                            CORE,
                            "nameservers: 10.10.126.202",
                            "nameservers: 10.10.0.11",
                        ),
                        (
                            "site-def.yaml",
                            "    unbound: 10.10.126.202         # omit only with the resolver decision External DNS\n",
                            "",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "a planned unbound VIP with external DNS is stale and fails",
                    splices: &[
                        (
                            CORE,
                            "unbound:\n  enabled: true\n  externalService:\n    enabled: true\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.10.126.202\n",
                            "unbound:\n  externalService:\n    enabled: false\n",
                        ),
                        (
                            CORE,
                            "nameservers: 10.10.126.202",
                            "nameservers: 10.10.0.11",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.serviceVips.unbound 10.10.126.202 is planned while the resolver is external DNS",
                    ],
                },
                Case {
                    name: "the built-in resolver needs the planned unbound VIP",
                    splices: &[(
                        "site-def.yaml",
                        "    unbound: 10.10.126.202         # omit only with the resolver decision External DNS\n",
                        "",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "the resolver is the built-in unbound while network.serviceVips.unbound is absent",
                    ],
                },
                Case {
                    name: "a raw Kea configuration is what the chart renders, so its hook parameters are compared",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: '{\"Dhcp4\": {\"hooks-libraries\": [{\"library\": \"/usr/lib/x86_64-linux-gnu/kea/hooks/libdhcp.so\", \"parameters\": {\"nico-nameservers\": \"10.10.126.202\", \"nico-ntpserver\": \"10.10.126.199,10.10.126.200,10.10.126.201\", \"nico-provisioning-server-ipv4\": \"10.10.126.190\"}}]}}'\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dhcp keaConfigJsonRaw hooks-libraries parameter nico-provisioning-server-ipv4 10.10.126.190, the nico-pxe VIP is 10.10.126.197",
                    ],
                },
                Case {
                    name: "a raw Kea configuration with the trailing commas Kea 2.2 reads past is read",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: '{\"Dhcp4\": {\"hooks-libraries\": [{\"library\": \"/usr/lib/x86_64-linux-gnu/kea/hooks/libdhcp.so\", \"parameters\": {\"nico-nameservers\": \"10.10.126.202\", \"nico-ntpserver\": \"10.10.126.199,10.10.126.200,10.10.126.201\", \"nico-provisioning-server-ipv4\": \"10.10.126.197\",},},],}}'\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "a raw Kea configuration repeating a key is refused as Kea refuses it, whatever the last value",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: '{\"Dhcp4\": {\"hooks-libraries\": [{\"library\": \"/usr/lib/x86_64-linux-gnu/kea/hooks/libdhcp.so\", \"parameters\": {\"nico-nameservers\": \"10.10.126.202\", \"nico-ntpserver\": \"10.10.126.199,10.10.126.200,10.10.126.201\", \"nico-provisioning-server-ipv4\": \"10.10.126.190\", \"nico-provisioning-server-ipv4\": \"10.10.126.197\"}}]}}'\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dhcp.config.keaConfigJsonRaw repeats the key Dhcp4.hooks-libraries[0].parameters.nico-provisioning-server-ipv4, which Kea refuses",
                    ],
                },
                Case {
                    name: "a keaConfigJsonRaw that is a non-empty map fails the chart's render",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: {Dhcp4: {}}\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dhcp.config.keaConfigJsonRaw is a map where the chart requires a string, so the chart does not render",
                    ],
                },
                Case {
                    name: "an empty keaConfigJsonRaw map is falsy to the chart and leaves the structured block in charge",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: {}\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| !observed(o).contains("keaConfigJsonRaw"),
                    observed_has: &[],
                },
                Case {
                    name: "an external Kea ConfigMap leaves the hook parameters unverified, a warning",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    enabled: false\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &[
                        "nico-dhcp.config.enabled is false, so the chart mounts an external Kea ConfigMap this tool does not read",
                    ],
                },
                Case {
                    name: "REST installed with External Secrets off fails: the credentials secret is never rendered",
                    splices: &[(
                        PREREQS,
                        "rest:\n  enabled: true\n",
                        "rest:\n  enabled: true\nexternalSecrets:\n  enabled: false\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "externalSecrets.enabled false while REST is installed with the in-cluster Postgres; the chart syncs the REST database credentials (nico-rest-pg-creds) through External Secrets only",
                    ],
                },
                Case {
                    name: "REST undecided by an unreadable word leaves the External Secrets gate unverified, a warning",
                    splices: &[
                        (
                            "site-def.yaml",
                            "  optional-components: [REST group]",
                            "  # optional-components: [REST group]",
                        ),
                        (
                            "site-def.yaml",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms $FLAGS",
                        ),
                        (
                            "site-def.yaml",
                            "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                            "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    FLAGS: { from: env }",
                        ),
                        (
                            PREREQS,
                            "rest:\n  enabled: true\n",
                            "rest:\n  enabled: true\nexternalSecrets:\n  enabled: false\n",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "externalSecrets.enabled false while rest.enabled is not false; the REST database credentials (nico-rest-pg-creds) would never be synced if setup.sh installs REST, which its `$FLAGS` (not readable here) may skip; not verified",
                    ],
                },
                Case {
                    name: "REST with an external Postgres leaves the credentials to the operator, a warning",
                    splices: &[(
                        PREREQS,
                        "postgresql:\n  enabled: true\n",
                        "postgresql:\n  enabled: false\n",
                    )],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "postgresql.enabled false while REST is installed: the REST database credentials (nico-rest-pg-creds in nico-rest) are the operator's to create before setup.sh",
                    ],
                },
                Case {
                    name: "REST undecided by an unreadable word of the command leaves its rows unapplied and warns",
                    splices: &[
                        (
                            "site-def.yaml",
                            "  optional-components: [REST group]",
                            "  # optional-components: [REST group]",
                        ),
                        (
                            "site-def.yaml",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms $FLAGS",
                        ),
                        (
                            "site-def.yaml",
                            "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204",
                            "    NICO_DPF_DPU_CLUSTER_VIP: 10.10.126.204\n    FLAGS: { from: env }",
                        ),
                        (
                            PREREQS,
                            "rest:\n  enabled: true\n",
                            "rest:\n  enabled: false\n",
                        ),
                        (
                            "helm-prereqs/values/nico-rest.yaml",
                            "global:\n",
                            "{{ not yaml\nglobal:\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &[
                        "rest.enabled false is not held to setup.command, whose `$FLAGS` cannot be read here and may skip REST",
                    ],
                },
                Case {
                    name: "a raw Kea configuration's other hook libraries are not read for the NICo parameters",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: '{\"Dhcp4\": {\"hooks-libraries\": [{\"library\": \"/usr/lib/x86_64-linux-gnu/kea/hooks/libdhcp_lease_cmds.so\", \"parameters\": {\"nico-provisioning-server-ipv4\": \"10.10.126.190\"}}, {\"library\": \"/usr/lib/x86_64-linux-gnu/kea/hooks/libdhcp.so\", \"parameters\": {\"nico-nameservers\": \"10.10.126.202\", \"nico-ntpserver\": \"10.10.126.199,10.10.126.200,10.10.126.201\", \"nico-provisioning-server-ipv4\": \"10.10.126.197\"}}]}}'\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "a raw Kea configuration that is not JSON fails, the chart rendering it verbatim",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: 'not: [json'\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["nico-dhcp.config.keaConfigJsonRaw is not JSON"],
                },
                Case {
                    name: "a raw Kea configuration in YAML fails even with matching hook parameters: Kea reads JSON",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: |\n      Dhcp4:\n        hooks-libraries:\n          - library: /usr/lib/x86_64-linux-gnu/kea/hooks/libdhcp.so\n            parameters:\n              nico-nameservers: 10.10.126.202\n              nico-ntpserver: 10.10.126.199,10.10.126.200,10.10.126.201\n              nico-provisioning-server-ipv4: 10.10.126.197\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["nico-dhcp.config.keaConfigJsonRaw is not JSON"],
                },
                Case {
                    name: "comments in a raw Kea configuration are read past, as Kea reads them",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: |\n      // the relay's hook parameters\n      {\"Dhcp4\": {\n        # structured elsewhere\n        \"hooks-libraries\": [{\"library\": \"/usr/lib/x86_64-linux-gnu/kea/hooks/libdhcp.so\", \"parameters\": {\"nico-nameservers\": \"10.10.126.202\", \"nico-ntpserver\": \"10.10.126.199,10.10.126.200,10.10.126.201\", \"nico-provisioning-server-ipv4\": \"10.10.126.190\"}}]\n      }} /* end */\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dhcp keaConfigJsonRaw hooks-libraries parameter nico-provisioning-server-ipv4 10.10.126.190, the nico-pxe VIP is 10.10.126.197",
                    ],
                },
                Case {
                    name: "an include directive inside a comment is text, so the parameters are still compared",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: |\n      // see <?include \"/etc/kea/x.json\"?> for the rest\n      {\"Dhcp4\": {\"hooks-libraries\": [{\"library\": \"/usr/lib/x86_64-linux-gnu/kea/hooks/libdhcp.so\", \"parameters\": {\"nico-nameservers\": \"10.10.126.202\", \"nico-ntpserver\": \"10.10.126.199,10.10.126.200,10.10.126.201\", \"nico-provisioning-server-ipv4\": \"10.10.126.190\"}}]}}\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dhcp keaConfigJsonRaw hooks-libraries parameter nico-provisioning-server-ipv4 10.10.126.190, the nico-pxe VIP is 10.10.126.197",
                    ],
                },
                Case {
                    name: "a raw Kea configuration with a block comment left open fails, as Kea refuses it",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: '{\"Dhcp4\": {}} /* open'\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["keaConfigJsonRaw is not JSON (an unterminated /* comment)"],
                },
                Case {
                    name: "a raw Kea configuration including another file is not verified here",
                    splices: &[(
                        CORE,
                        "    kea:\n      hookParameters:\n",
                        "    keaConfigJsonRaw: '{\"Dhcp4\": <?include \"/etc/kea/hooks.json\"?>}'\n    kea:\n      hookParameters:\n",
                    )],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &["keaConfigJsonRaw includes another file"],
                },
                Case {
                    name: "a raw local-data record beside the structured list is a second answer for the name",
                    splices: &[(
                        CORE,
                        "  localConfig:\n    forwarders.conf: |\n",
                        "  localConfig:\n    nico_local_unknowndomain.conf: |\n      server:\n          local-data: \"carbide-api.forge. 300 IN A 10.10.126.209\"\n    forwarders.conf: |\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "unbound localData carbide-api.forge 10.10.126.208,10.10.126.209, expected 10.10.126.208",
                    ],
                },
                Case {
                    name: "a raw local-data record is matched to its name without regard to case",
                    splices: &[(
                        CORE,
                        "  localConfig:\n    forwarders.conf: |\n",
                        "  localConfig:\n    nico_local_unknowndomain.conf: |\n      server:\n          local-data: \"CARBIDE-API.FORGE. 300 IN A 10.10.126.209\"\n    forwarders.conf: |\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "unbound localData carbide-api.forge 10.10.126.208,10.10.126.209, expected 10.10.126.208",
                    ],
                },
                Case {
                    name: "without a MetalLB collateral, an annotation MetalLB would refuse is this row's finding",
                    splices: &[
                        (
                            "site-def.yaml",
                            "  metallbConfig: ./helm-prereqs/values/metallb-config.yaml\n",
                            "",
                        ),
                        (
                            CORE,
                            "metallb.universe.tf/loadBalancerIPs: 10.10.126.198\n",
                            "metallb.universe.tf/loadBalancerIPs: nonsense\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "loadBalancerIPs MetalLB would refuse or not read: nico-ssh-console-rs.externalService `nonsense`",
                    ],
                },
                Case {
                    name: "a class-less raw local-data record is read like one with IN",
                    splices: &[(
                        CORE,
                        "  localConfig:\n    forwarders.conf: |\n",
                        "  localConfig:\n    nico_local_unknowndomain.conf: |\n      server:\n          local-data: \"carbide-api.forge. A 10.10.126.209\"\n    forwarders.conf: |\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "unbound localData carbide-api.forge 10.10.126.208,10.10.126.209, expected 10.10.126.208",
                    ],
                },
                Case {
                    name: "a disabled API Service serves no VIP for the planned serviceVips.api",
                    splices: &[(
                        CORE,
                        "  externalService:\n    enabled: true\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.10.126.208   # external pool",
                        "  externalService:\n    enabled: false\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.10.126.208   # external pool",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-api.externalService.enabled is omitted or false, so no Service serves network.serviceVips.api",
                    ],
                },
                Case {
                    name: "an API Service without enabled: true is not rendered, the chart defaulting it to false",
                    splices: &[(
                        CORE,
                        "  externalService:\n    enabled: true\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.10.126.208   # external pool",
                        "  externalService:\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.10.126.208   # external pool",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-api.externalService.enabled is omitted or false, so no Service serves network.serviceVips.api",
                    ],
                },
                Case {
                    name: "a second localData entry for a name is a second answer, not hidden by the first",
                    splices: &[(
                        CORE,
                        "    - name: carbide-api.forge\n      addresses: [10.10.126.208]\n",
                        "    - name: carbide-api.forge\n      addresses: [10.10.126.208]\n    - name: carbide-api.forge\n      addresses: [10.10.126.209]\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "unbound localData carbide-api.forge 10.10.126.208,10.10.126.209, expected 10.10.126.208",
                    ],
                },
                Case {
                    name: "a disabled PXE Service serves no VIP, whatever its annotation says",
                    splices: &[(
                        CORE,
                        "    enabled: true\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.10.126.197",
                        "    enabled: false\n    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.10.126.197",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-pxe.externalService.enabled is omitted or false, so no Service serves the PXE VIP Kea hands out as provisioningServer",
                    ],
                },
                Case {
                    name: "DNS per-pod pins count only for a rendered Service",
                    splices: &[(
                        CORE,
                        "nico-dns:\n  externalService:\n    enabled: true\n",
                        "nico-dns:\n  externalService:\n    enabled: false\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dns.externalService.enabled is omitted or false, so no per-pod Service serves network.serviceVips.dns",
                    ],
                },
                Case {
                    name: "the unbound subchart must be enabled for the built-in resolver, the umbrella chart's default being off",
                    splices: &[
                        (
                            CORE,
                            "unbound:\n  enabled: true\n  externalService:\n",
                            "unbound:\n  externalService:\n",
                        ),
                        (
                            "site-def.yaml",
                            "decisions:                         # one key per register entry; value = the option's short name, a list for `Any of` entries\n",
                            "decisions:                         # one key per register entry; value = the option's short name, a list for `Any of` entries\n  recursive-resolver-for-managed-machines: Built-in unbound\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "unbound.enabled is omitted or false (the umbrella chart's default), so the unbound subchart is not deployed while the resolver is the built-in unbound",
                    ],
                },
                Case {
                    name: "a disabled DHCP Service serves no VIP for the planned serviceVips.dhcp",
                    splices: &[(
                        CORE,
                        "nico-dhcp:\n  externalService:\n    enabled: true\n",
                        "nico-dhcp:\n  externalService:\n    enabled: false\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dhcp.externalService.enabled is omitted or false, so no Service serves network.serviceVips.dhcp",
                    ],
                },
                Case {
                    name: "a disabled SSH console Service serves no VIP for the planned serviceVips.sshConsole",
                    splices: &[(
                        CORE,
                        "nico-ssh-console-rs:\n  externalService:\n    enabled: true\n",
                        "nico-ssh-console-rs:\n  externalService:\n    enabled: false\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-ssh-console-rs.externalService.enabled is omitted or false, so no Service serves network.serviceVips.sshConsole",
                    ],
                },
                Case {
                    name: "a localConfig conf the chart does not render fails, its records reaching no resolver",
                    splices: &[(
                        CORE,
                        "  localConfig:\n    forwarders.conf: |\n",
                        "  localConfig:\n    extra.conf: |\n      server:\n          verbosity: 1\n    forwarders.conf: |\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "unbound.localConfig.extra.conf is not a file the unbound chart renders",
                    ],
                },
                Case {
                    name: "a Service of another type than LoadBalancer is never served a VIP",
                    splices: &[(
                        CORE,
                        "nico-dns:\n  externalService:\n    enabled: true\n",
                        "nico-dns:\n  externalService:\n    enabled: true\n    type: ClusterIP\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dns.externalService.type is ClusterIP; MetalLB allocates VIPs to LoadBalancer Services only",
                    ],
                },
                Case {
                    name: "an empty Service type is the chart's default LoadBalancer",
                    splices: &[(
                        CORE,
                        "nico-dns:\n  externalService:\n    enabled: true\n",
                        "nico-dns:\n  externalService:\n    enabled: true\n    type: \"\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["all hold"],
                },
                Case {
                    name: "a planned relay VIP with the relay switched off fails",
                    splices: &[
                        (
                            "site-def.yaml",
                            "  # forgeServiceVipPrefixV6: fd00:10:10:126::/64",
                            "  forgeServiceVipPrefixV6: fd00:10:10:126::/64",
                        ),
                        (
                            "site-def.yaml",
                            "    # dhcpV6: fd00:10:10:126::194",
                            "    dhcpV6: fd00:10:10:126::194",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "network.serviceVips.dhcpV6 is planned while nico-dhcp.dhcp.v6Enabled and v6ExternalService.enabled are not both true",
                    ],
                },
                Case {
                    name: "the DHCPv6 relay switched on needs a planned and pinned VIP",
                    splices: &[(
                        CORE,
                        "nico-dhcp:\n  externalService:",
                        "nico-dhcp:\n  dhcp:\n    v6Enabled: true\n  v6ExternalService:\n    enabled: true\n  externalService:",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dhcp.v6ExternalService has no metallb.universe.tf/loadBalancerIPs annotation while dhcp.v6Enabled and v6ExternalService.enabled are true",
                        "dhcp.v6Enabled and v6ExternalService.enabled are true while network.serviceVips.dhcpV6 is absent",
                    ],
                },
                Case {
                    name: "an unbound VIP in the metallb.io spelling alone pins nothing for the Helm row",
                    splices: &[
                        (
                            CORE,
                            "    annotations:\n      metallb.universe.tf/loadBalancerIPs: 10.10.126.202\n",
                            "    annotations:\n      metallb.io/loadBalancerIPs: 10.10.126.202\n",
                        ),
                        // Pinned so the row reads the annotation itself: unpinned, the
                        // derived readers load the values first and refuse the spelling.
                        (
                            "site-def.yaml",
                            "  # credential-store: Vault KV",
                            "  credential-store: Vault KV\n  managed-host-dpu-generation: BF3",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "unbound.externalService has no metallb.universe.tf/loadBalancerIPs annotation",
                    ],
                },
                Case {
                    name: "two DNS replicas on one IPv6 address in two spellings fail",
                    splices: &[(
                        CORE,
                        "      - metallb.universe.tf/loadBalancerIPs: 10.10.126.195\n      - metallb.universe.tf/loadBalancerIPs: 10.10.126.196\n",
                        "      - metallb.universe.tf/loadBalancerIPs: 2001:db8::53\n      - metallb.universe.tf/loadBalancerIPs: 2001:db8:0:0:0:0:0:53\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dns per-pod VIP 2001:db8:0:0:0:0:0:53 is listed for two replicas",
                    ],
                },
                Case {
                    name: "two DNS replicas on one VIP fail",
                    splices: &[(
                        CORE,
                        "      - metallb.universe.tf/loadBalancerIPs: 10.10.126.196\n",
                        "      - metallb.universe.tf/loadBalancerIPs: 10.10.126.195\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dns per-pod VIP 10.10.126.195 is listed for two replicas",
                    ],
                },
                Case {
                    name: "an empty per-pod entry leaves its replica unpinned whatever follows",
                    splices: &[(
                        CORE,
                        "      - metallb.universe.tf/loadBalancerIPs: 10.10.126.195\n",
                        "      - metallb.universe.tf/loadBalancerIPs: \"\"\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "nico-dns per-pod entry 0 pins no VIP, so replica 0 takes any address",
                    ],
                },
                Case {
                    name: "a site-agent address whose host merely contains nico-api fails",
                    splices: &[(
                        "helm-prereqs/values/nico-site-agent.yaml",
                        "CORE_GRPC_ADDRESS: \"nico-api.nico-system.svc.cluster.local:1079\"",
                        "CORE_GRPC_ADDRESS: \"not-nico-api:1079\"",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["CORE_GRPC_ADDRESS not-nico-api:1079 does not name nico-api"],
                },
                Case {
                    name: "rms.enabled on against --skip-rms with no components pin warns: it may retain an existing release",
                    splices: &[
                        (
                            "site-def.yaml",
                            "  optional-components: [REST group]",
                            "  # optional-components: [REST group]",
                        ),
                        (PREREQS, "rms:\n  enabled: false", "rms:\n  enabled: true"),
                    ],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &[
                        "rms.enabled true provisions RMS prerequisites while rms says no in-cluster RMS",
                    ],
                },
                Case {
                    name: "another deployer with an external RMS and rms.enabled false is not asked for the in-cluster install",
                    splices: &[
                        (
                            "site-def.yaml",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                            "command: python3 tools/deploy.py --site dc1",
                        ),
                        (
                            "site-def.yaml",
                            "  optional-components: [REST group]",
                            "  optional-components: [REST group, RMS]",
                        ),
                        (
                            CORE,
                            "nico-api:\n",
                            "nico-api:\n  rms:\n    apiUrl: https://rms.example.net\n",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "CARBIDE_ADDRESS, the agent's fallback, stands in for CORE_GRPC_ADDRESS",
                    splices: &[(
                        "helm-prereqs/values/nico-site-agent.yaml",
                        "CORE_GRPC_ADDRESS:",
                        "CARBIDE_ADDRESS:",
                    )],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "NICO_ADDRESS alone is read by no release and fails",
                    splices: &[(
                        "helm-prereqs/values/nico-site-agent.yaml",
                        "CORE_GRPC_ADDRESS:",
                        "NICO_ADDRESS:",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["NICO_ADDRESS is set but no site-agent release reads it"],
                },
                Case {
                    name: "a forward-addr with a trailing comment is read without it",
                    splices: &[(
                        CORE,
                        "          forward-addr: 10.10.0.12\n",
                        "          forward-addr: 10.10.0.12   # provisional\n",
                    )],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "raw local-data records in a localConfig conf stand in for the localData list",
                    splices: &[
                        (
                            CORE,
                            "  localData:\n    - name: carbide-api.forge\n      addresses: [10.10.126.208]\n    - name: nico-api.forge\n      addresses: [10.10.126.208]\n    - name: carbide-pxe.forge\n      addresses: [10.10.126.197]\n    - name: nico-pxe.forge\n      addresses: [10.10.126.197]\n    - name: carbide-static-pxe.forge\n      addresses: [10.10.126.197]\n    - name: carbide-ntp.forge\n      addresses: [10.10.126.199, 10.10.126.200, 10.10.126.201]\n    - name: nico-ntp.forge\n      addresses: [10.10.126.199, 10.10.126.200, 10.10.126.201]\n    - name: unbound.forge\n      addresses: [10.10.126.202]\n",
                            "",
                        ),
                        (
                            CORE,
                            "          forward-addr: 10.10.0.12\n",
                            "          forward-addr: 10.10.0.12\n    nico_local_unknowndomain.conf: |\n      server:\n          local-zone: \"forge.\" static\n          local-data: \"carbide-api.forge. 300 IN A 10.10.126.208\"\n          local-data: \"nico-api.forge. 300 IN A 10.10.126.208\"\n          local-data: \"carbide-pxe.forge. 300 IN A 10.10.126.197\"\n          local-data: \"nico-pxe.forge. 300 IN A 10.10.126.197\"\n          local-data: \"carbide-static-pxe.forge. 300 IN A 10.10.126.197\"\n          local-data: \"carbide-ntp.forge. 300 IN A 10.10.126.199\"\n          local-data: \"carbide-ntp.forge. 300 IN A 10.10.126.200\"\n          local-data: \"carbide-ntp.forge. 300 IN A 10.10.126.201\"\n          local-data: \"nico-ntp.forge. 300 IN A 10.10.126.199\"\n          local-data: \"nico-ntp.forge. 300 IN A 10.10.126.200\"\n          local-data: \"nico-ntp.forge. 300 IN A 10.10.126.201\"\n          local-data: \"unbound.forge. 300 IN A 10.10.126.202\"   # the resolver\n",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "a localData entry without addresses warns",
                    splices: &[(
                        CORE,
                        "    - name: unbound.forge\n      addresses: [10.10.126.202]\n",
                        "    - name: unbound.forge\n      addresses: []\n",
                    )],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &["unbound localData unbound.forge has no addresses"],
                },
                Case {
                    name: "BF4 pinned without its seed entry fails",
                    splices: &[(
                        "site-def.yaml",
                        "  build-host: Yes\n",
                        "  build-host: Yes\n  managed-host-dpu-generation: BF4 generic\n",
                    )],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "vault.kvSeeds lacks machines/all_dpus/factory_default/bmc-metadata-items/bf4",
                    ],
                },
                Case {
                    name: "a BF4 generation the TOML selects needs the bf4 seed when nothing pins it",
                    splices: &[
                        (
                            "site-def.yaml",
                            "  dpu: { model: BlueField-3 B3220, generation: BF3 }\n",
                            "",
                        ),
                        (
                            CORE,
                            "      [secrets]\n",
                            "      [dpf.deployments.bf4_generic]\n      bluefield_software = \"x\"\n\n      [secrets]\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "vault.kvSeeds lacks machines/all_dpus/factory_default/bmc-metadata-items/bf4",
                    ],
                },
                Case {
                    name: "a BF4 that is only a candidate under another deployer does not demand the seed",
                    splices: &[
                        (
                            "site-def.yaml",
                            "  dpu: { model: BlueField-3 B3220, generation: BF3 }\n",
                            "",
                        ),
                        (
                            "site-def.yaml",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                            "command: python3 tools/deploy-site.py --site site1",
                        ),
                        (
                            CORE,
                            "      [secrets]\n",
                            "      [dpf.deployments.bf4_generic]\n      bluefield_software = \"x\"\n\n      [secrets]\n",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &[],
                },
                Case {
                    name: "REST enabled in the values while the command skips it fails when nothing pins the group",
                    splices: &[
                        (
                            "site-def.yaml",
                            "  optional-components: [REST group]",
                            "  # optional-components left to the command",
                        ),
                        (
                            "site-def.yaml",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms --skip-rest",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["rest.enabled true, setup.command says no REST group"],
                },
                Case {
                    name: "REST unticked skips the REST rows",
                    splices: &[
                        (
                            "site-def.yaml",
                            "optional-components: [REST group]",
                            "optional-components: []",
                        ),
                        (PREREQS, "rest:\n  enabled: true", "rest:\n  enabled: false"),
                    ],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["skipped REST rows"],
                },
            ],
        );
    }

    /// A REST values file a site does not deploy is not read: with the REST group unticked
    /// a broken one leaves the other rows standing.
    #[test]
    fn an_unticked_rest_file_is_not_read() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "  optional-components: [REST group]",
            "  optional-components: []",
        );
        ex.splice(
            PREREQS,
            "rest:\n  enabled: true\n",
            "rest:\n  enabled: false\n",
        );
        ex.splice(
            "helm-prereqs/values/nico-rest.yaml",
            "nico-rest-api:",
            "nico-rest-api: [",
        );
        let o = ex
            .try_run(helm_prereqs_rules)
            .expect("the REST file is not read");
        assert!(!matches!(o, Outcome::Fail { .. }), "{o:?}");
    }

    /// An advertisement restricted to nodes or peers covers no pool for certain.
    #[test]
    fn a_restricted_advertisement_leaves_coverage_unevaluated() {
        let ex = Example::new();
        ex.splice(
            "helm-prereqs/values/metallb-config.yaml",
            "spec:\n  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
            "spec:\n  nodeSelectors:\n    - matchLabels:\n        kubernetes.io/hostname: sc1\n  ipAddressPools:\n    - vip-pool-internal\n    - vip-pool-external\n",
        );
        let o = ex.run(metallb_rules);
        assert!(observed(&o).contains("by selectors not evaluated"), "{o:?}");
        assert!(
            matches!(o, Outcome::Warn { .. }),
            "coverage no advertisement confirms is not a pass: {o:?}"
        );
    }

    /// A mixed fleet is an upper bound on the admin demand, but not down to zero: a segment
    /// the reserved block fills leaves no address for the hosts that boot there.
    #[test]
    fn a_mixed_fleet_still_needs_one_admin_address() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment, Zero-DPU hosts]",
        );
        ex.splice(
            "site-def.yaml",
            "admin:           { prefix: 10.10.60.0/24, gateway: 10.10.60.1, mtu: 9000 }",
            "admin:           { prefix: 10.10.60.0/30, gateway: 10.10.60.1, mtu: 9000 }",
        );
        let o = ex.run(admin_segment);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("has no usable address beyond the reserved block")),
            "{o:?}"
        );
    }

    /// A hostInband segment a mixed fleet boots on needs at least one address: none fails,
    /// where a shortfall against the upper bound only warns.
    #[test]
    fn a_host_inband_segment_with_no_usable_address_fails_for_a_mixed_fleet() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment, Zero-DPU hosts]",
        );
        ex.splice(
            "site-def.yaml",
            "prefix: 10.10.72.0/23, gateway: 10.10.72.1",
            "prefix: 10.10.72.0/31, gateway: 10.10.72.1",
        );
        ex.splice(
            "helm-prereqs/values/nico-core.yaml",
            "      reserve_first = 2\n",
            "      reserve_first = 2\n\n      [networks.inband]\n      type = \"hostinband\"\n      prefix = \"10.10.72.0/31\"\n      gateway = \"10.10.72.1\"\n      mtu = 9000\n      reserve_first = 1\n",
        );
        match ex.run(pools) {
            Outcome::Fail { observed, fix } => {
                assert!(
                    observed.contains("hostInband segments: 0 for 128 hosts"),
                    "{observed}"
                );
                assert!(fix.contains("network.segments.hostInband"), "{fix}");
            }
            other => panic!("expected a failure: {other:?}"),
        }
    }

    /// Core allocates from the tables it has: a planned hostInband segment with no
    /// `hostinband` table for its prefix counts nothing while the fleet needs it, and the
    /// observed says why.
    #[test]
    fn a_planned_host_inband_segment_without_a_core_table_is_not_credited() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment]",
            "managed-host-boot-paths: [DPU hosts booting through the DPU on the Admin segment, Zero-DPU hosts]",
        );
        match ex.run(pools) {
            Outcome::Fail { observed, .. } => {
                assert!(
                    observed.contains("hostInband segments: 0 for 128 hosts"),
                    "{observed}"
                );
                assert!(
                    observed.contains(
                        "hostInband segment 10.10.72.0/23 has no hostinband table with its prefix in the TOML"
                    ),
                    "{observed}"
                );
            }
            other => panic!("expected a failure: {other:?}"),
        }
    }

    /// A site TOML the chart does not render (`siteConfig.enabled: false`) credits no table:
    /// the admin segment keeps Core's default, a hostInband segment has nothing to allocate.
    #[test]
    fn a_disabled_site_toml_credits_no_table() {
        let ex = Example::new();
        ex.splice(CORE, "type = \"underlay\"", "type = \"hostinband\"");
        let inband: IpNet = "10.10.72.0/23".parse().unwrap();
        let reserved = |ex: &Example| {
            let site_def = ex.path("site-def.yaml");
            let sd = crate::sitedef::load(&site_def).unwrap();
            let dec = crate::gate::effective_decisions(&sd, crate::register::Register::builtin());
            let ctx = Ctx {
                sd: &sd,
                site_def_path: &site_def,
                decisions: &dec,
                evidence: None,
            };
            (
                admin_reserve_first(&ctx).unwrap(),
                network_reserve_first(&ctx, "hostinband", inband, 1, false)
                    .unwrap()
                    .map(|(r, _)| r),
            )
        };
        assert_eq!(reserved(&ex), (5, Some(2)));
        ex.splice(
            CORE,
            "  siteConfig:\n    enabled: true\n",
            "  siteConfig:\n    enabled: false\n",
        );
        assert_eq!(reserved(&ex), (ADMIN_RESERVED, None));
    }

    /// A `[pools.lo-ip]` range Core cannot read is named by index and field, not left out
    /// of the pool's capacity in silence.
    #[test]
    fn a_malformed_loopback_range_is_named() {
        let ex = Example::new();
        ex.splice(
            CORE,
            "prefix = \"10.10.62.0/24\"",
            "ranges = [{ start = \"10.10.62.x\", end = \"10.10.62.100\" }, { start = \"10.10.62.200\", end = \"10.10.62.150\" }, { end = \"10.10.62.250\" }]",
        );
        let o = ex.run(pools);
        assert!(
            matches!(&o, Outcome::Fail { observed, fix }
                if observed.contains("[pools.lo-ip] ranges[0] start \"10.10.62.x\" is not an IPv4 address")
                    && observed.contains("[pools.lo-ip] ranges[1] start 10.10.62.200 is above its end 10.10.62.150")
                    && observed.contains("[pools.lo-ip] ranges[2] has no start")
                    && fix.contains("[pools.lo-ip] range")),
            "{o:?}"
        );
    }

    /// A `[pools.lo-ip] ranges` that is no array is named, not read as no range at all.
    #[test]
    fn a_ranges_value_that_is_no_array_is_named() {
        let ex = Example::new();
        ex.splice(
            CORE,
            "prefix = \"10.10.62.0/24\"",
            "ranges = \"10.10.62.1-10.10.62.200\"",
        );
        let o = ex.run(pools);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("[pools.lo-ip] ranges is") && observed.contains("not an array")),
            "{o:?}"
        );
    }

    /// The managed DPUs take one loopback each from `[pools.lo-ip]`; a pool below the count
    /// fails the pools row.
    #[test]
    fn a_managed_dpu_loopback_pool_too_small_for_the_dpus_fails() {
        let ex = Example::new();
        ex.splice(
            CORE,
            "      [pools.lo-ip]\n      type = \"ipv4\"\n      prefix = \"10.10.62.0/24\"\n",
            "      [pools.lo-ip]\n      type = \"ipv4\"\n      prefix = \"10.10.62.0/26\"\n",
        );
        match ex.run(pools) {
            Outcome::Fail { observed, fix } => {
                assert!(
                    observed.contains("managed DPU loopbacks: 64 for 128 dpus"),
                    "{observed}"
                );
                assert!(fix.contains("[pools.lo-ip]"), "{fix}");
            }
            other => panic!("expected a failure: {other:?}"),
        }
    }

    /// Managed DPUs planned with no `[pools.lo-ip]` to draw from fail the row: Core would
    /// have no loopback for them. With no managed DPU the pool is not needed.
    #[test]
    fn a_missing_managed_dpu_loopback_pool_fails_while_dpus_are_planned() {
        let ex = Example::new();
        ex.splice(
            CORE,
            "      [pools.lo-ip]\n      type = \"ipv4\"\n      prefix = \"10.10.62.0/24\"\n",
            "",
        );
        match ex.run(pools) {
            Outcome::Fail { observed, fix } => {
                assert!(
                    observed
                        .contains("[pools.lo-ip] absent from the TOML while counts.dpus is 128"),
                    "{observed}"
                );
                assert!(fix.contains("add [pools.lo-ip]"), "{fix}");
            }
            other => panic!("expected a failure: {other:?}"),
        }
        ex.splice("site-def.yaml", "dpus: 128,", "dpus: 0,");
        assert!(
            !matches!(ex.run(pools), Outcome::Fail { .. }),
            "{:?}",
            ex.run(pools)
        );
    }

    /// The managed pool may hand out none of the control-plane DPU loopbacks the ISO
    /// builder assigns (`forgeDpuLoopbackPrefix` network + 1..=3 here), the site definition
    /// stating `network.pools.dpuLoopback` or not.
    #[test]
    fn a_managed_pool_handing_out_a_control_plane_loopback_fails() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "    dpuLoopback: { prefix: 10.10.62.0/24 }",
            "    # dpuLoopback omitted",
        );
        ex.splice(
            CORE,
            "      [pools.lo-ip]\n      type = \"ipv4\"\n      prefix = \"10.10.62.0/24\"\n",
            "      [pools.lo-ip]\n      type = \"ipv4\"\n      ranges = [{ start = \"10.10.63.129\", end = \"10.10.63.254\" }, { start = \"10.10.62.1\", end = \"10.10.62.100\" }]\n",
        );
        match ex.run(pools) {
            Outcome::Fail { observed, fix } => {
                assert!(
                    observed.contains(
                        "[pools.lo-ip] hands out 10.10.63.129, 10.10.63.130, 10.10.63.131, control-plane DPU loopbacks in forgeDpuLoopbackPrefix 10.10.63.128/26"
                    ),
                    "{observed}"
                );
                assert!(fix.contains("move [pools.lo-ip]"), "{fix}");
            }
            other => panic!("expected a failure: {other:?}"),
        }
        // Clear of them, the same pool passes its rows.
        ex.splice(CORE, "start = \"10.10.63.129\"", "start = \"10.10.63.132\"");
        let o = ex.run(pools);
        assert!(!matches!(o, Outcome::Fail { .. }), "{o:?}");
    }

    /// Overlapping ranges hand out each address once: the count is the union, not the sum.
    #[test]
    fn overlapping_loopback_ranges_are_counted_once() {
        let ex = Example::new();
        ex.splice(
            CORE,
            "      [pools.lo-ip]\n      type = \"ipv4\"\n      prefix = \"10.10.62.0/24\"\n",
            "      [pools.lo-ip]\n      type = \"ipv4\"\n      ranges = [{ start = \"10.10.62.1\", end = \"10.10.62.80\" }, { start = \"10.10.62.41\", end = \"10.10.62.120\" }]\n",
        );
        let o = ex.run(pools);
        assert!(
            matches!(o, Outcome::Fail { .. })
                && observed(&o).contains("managed DPU loopbacks: 120 for 128 dpus"),
            "{o:?}"
        );
    }

    /// Over L2 as over BGP, a pool that holds a VIP has to be covered by an advertisement.
    #[test]
    fn l2_mode_requires_an_advertisement_that_covers_each_vip_pool() {
        use serde::Deserialize as _;
        let ex = Example::new();
        let path = ex.path("helm-prereqs/values/metallb-config.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        let pools: Vec<serde_yaml::Value> = serde_yaml::Deserializer::from_str(&text)
            .map(|d| serde_yaml::Value::deserialize(d).unwrap())
            .filter(|v| v.get("kind").and_then(serde_yaml::Value::as_str) == Some("IPAddressPool"))
            .collect();
        let write = |l2: &str| {
            let mut docs: Vec<String> = pools
                .iter()
                .map(|p| serde_yaml::to_string(p).unwrap())
                .collect();
            docs.push(l2.to_string());
            std::fs::write(&path, docs.join("---\n")).unwrap();
        };
        write(
            "apiVersion: metallb.io/v1beta1\nkind: L2Advertisement\nmetadata:\n  name: unused\nspec:\n  ipAddressPools: [no-such-pool]\n",
        );
        match ex.run(metallb_rules) {
            Outcome::Fail { observed, .. } => {
                assert!(
                    observed.contains("no L2Advertisement covers it"),
                    "{observed}"
                )
            }
            other => panic!("an uncovered pool is a failure: {other:?}"),
        }
        write(
            "apiVersion: metallb.io/v1beta1\nkind: L2Advertisement\nmetadata:\n  name: all\nspec: {}\n",
        );
        match ex.run(metallb_rules) {
            Outcome::Warn { observed, .. } => assert!(observed.contains("L2 mode"), "{observed}"),
            other => panic!("an advertisement over every pool is the L2 warning: {other:?}"),
        }
        // Announced from named interfaces only, which a node may lack: coverage is not
        // evaluated, so the pools are not read as covered.
        write(
            "apiVersion: metallb.io/v1beta1\nkind: L2Advertisement\nmetadata:\n  name: all\nspec:\n  interfaces: [eno9]\n",
        );
        let o = ex.run(metallb_rules);
        assert!(
            observed(&o).contains("not evaluated"),
            "an interface-restricted L2 advertisement covers no pool for certain: {o:?}"
        );
        write("");
        match ex.run(metallb_rules) {
            Outcome::Fail { observed, .. } => assert!(
                observed.contains("nothing announces it: no BGPPeer, no L2Advertisement"),
                "{observed}"
            ),
            other => panic!("pools without peer or advertisement fail: {other:?}"),
        }
    }

    /// `kubectl apply` reads a `kind: List`; so does the MetalLB loader, item by item.
    #[test]
    fn a_kind_list_manifest_is_read_item_by_item() {
        use serde::Deserialize as _;
        let ex = Example::new();
        let path = ex.path("helm-prereqs/values/metallb-config.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        let items: Vec<serde_yaml::Value> = serde_yaml::Deserializer::from_str(&text)
            .map(|d| serde_yaml::Value::deserialize(d).unwrap())
            .filter(|v| !v.is_null())
            .collect();
        let mut list = serde_yaml::Mapping::new();
        list.insert("apiVersion".into(), "v1".into());
        list.insert("kind".into(), "List".into());
        list.insert("items".into(), serde_yaml::Value::Sequence(items));
        std::fs::write(&path, serde_yaml::to_string(&list).unwrap()).unwrap();
        let o = ex.run(metallb_rules);
        assert!(matches!(o, Outcome::Pass(_)), "{o:?}");
    }

    /// The notes that hold in either mode (every pool `autoAssign: false`, a pin MetalLB
    /// may not assign) reach the L2 row as they do the BGP row.
    #[test]
    fn l2_mode_keeps_the_notes_shared_with_bgp() {
        use serde::Deserialize as _;
        let ex = Example::new();
        let path = ex.path("helm-prereqs/values/metallb-config.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut docs: Vec<String> = serde_yaml::Deserializer::from_str(&text)
            .map(|d| serde_yaml::Value::deserialize(d).unwrap())
            .filter(|v| v.get("kind").and_then(serde_yaml::Value::as_str) == Some("IPAddressPool"))
            .map(|mut v| {
                v["spec"]["autoAssign"] = serde_yaml::Value::Bool(false);
                serde_yaml::to_string(&v).unwrap()
            })
            .collect();
        docs.push(
            "apiVersion: metallb.io/v1beta1\nkind: L2Advertisement\nmetadata:\n  name: all\nspec: {}\n"
                .to_string(),
        );
        std::fs::write(&path, docs.join("---\n")).unwrap();
        let o = ex.run(metallb_rules);
        assert!(matches!(o, Outcome::Warn { .. }), "{o:?}");
        let obs = observed(&o);
        assert!(
            obs.contains("L2 mode") && obs.contains("every IPAddressPool has autoAssign: false"),
            "observed `{obs}`"
        );
    }

    #[test]
    fn canonical_text_equates_address_spellings_only() {
        assert_eq!(canonical("fd00:0:0:0::/64"), canonical("fd00::/64"));
        assert_eq!(
            canonical("10.10.0.21,fd00:0:0:0::21"),
            canonical("10.10.0.21, fd00::21")
        );
        assert_ne!(canonical("10.10.0.21"), canonical("10.10.0.22"));
        assert_eq!(canonical("site1"), "site1");
        assert_eq!(
            canonical("1024500..1024600, 1024700..1024800"),
            canonical("1024700..1024800, 1024500..1024600"),
            "the same ranges in another order are the same pool"
        );
    }

    /// Two collaterals may share a file name; the same-file rule tells them apart by path.
    #[test]
    fn files_sharing_a_name_are_still_two_files() {
        let ex = Example::new();
        std::fs::copy(
            ex.path("control-plane-dpu/site.yaml"),
            ex.path("control-plane-dpu/nico-core.yaml"),
        )
        .unwrap();
        ex.splice(
            "site-def.yaml",
            "cpDpuSiteYaml: ./control-plane-dpu/site.yaml",
            "cpDpuSiteYaml: ./control-plane-dpu/nico-core.yaml",
        );
        let o = ex.run(prefixes);
        assert!(matches!(o, Outcome::Pass(_)), "{o:?}");
    }

    /// `setup.sh --metallb-config` takes a kustomize directory; the loader reads its plain
    /// resources and refuses one it would have to render.
    #[test]
    fn a_kustomize_directory_of_plain_resources_loads() {
        let ex = Example::new();
        let dir = ex.path("helm-prereqs/values/metallb");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::rename(
            ex.path("helm-prereqs/values/metallb-config.yaml"),
            dir.join("metallb.yaml"),
        )
        .unwrap();
        std::fs::write(
            dir.join("kustomization.yaml"),
            "resources:\n  - metallb.yaml\n",
        )
        .unwrap();
        ex.splice(
            "site-def.yaml",
            "metallbConfig: ./helm-prereqs/values/metallb-config.yaml",
            "metallbConfig: ./helm-prereqs/values/metallb",
        );
        let o = ex.run(metallb_rules);
        assert!(matches!(o, Outcome::Pass(_)), "{o:?}");
        // Generator settings without generators and build annotations change no resource.
        std::fs::write(
            dir.join("kustomization.yaml"),
            "apiVersion: kustomize.config.k8s.io/v1beta1\nkind: Kustomization\ngeneratorOptions:\n  disableNameSuffixHash: true\nbuildMetadata: [originAnnotations]\nresources:\n  - metallb.yaml\n",
        )
        .unwrap();
        let o = ex.run(metallb_rules);
        assert!(matches!(o, Outcome::Pass(_)), "{o:?}");
        std::fs::write(
            dir.join("kustomization.yaml"),
            "resources:\n  - metallb.yaml\npatches:\n  - path: p.yaml\n",
        )
        .unwrap();
        let err = ex.try_run(metallb_rules).unwrap_err().to_string();
        assert!(err.contains("`patches` cannot be read directly"), "{err}");
        // A namespace transform moves every resource: the raw files no longer say where
        // the pools and peers land.
        std::fs::write(
            dir.join("kustomization.yaml"),
            "namespace: default\nresources:\n  - metallb.yaml\n",
        )
        .unwrap();
        let err = ex.try_run(metallb_rules).unwrap_err().to_string();
        assert!(
            err.contains("`namespace` renames every resource's namespace"),
            "{err}"
        );
    }

    /// A site whose MetalLB another tool renders names no `metallbConfig`: its rows skip,
    /// the rows that read it as one input of several still run, and a `--metallb-config`
    /// switch with nothing to compare against is a failure.
    #[test]
    fn an_unnamed_metallb_config_skips_its_rows() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "  metallbConfig: ./helm-prereqs/values/metallb-config.yaml\n",
            "",
        );
        match ex.run(metallb_rules) {
            Outcome::Skip(s) => assert!(s.contains("metallbConfig"), "{s}"),
            o => panic!("expected a skip: {o:?}"),
        }
        for (name, check) in [
            ("prefixes", prefixes as crate::harness::CheckFn),
            ("helm-prereqs", helm_prereqs_rules),
            ("collaterals", collaterals_present),
        ] {
            let o = ex.run(check);
            assert!(!matches!(o, Outcome::Fail { .. }), "{name}: {o:?}");
        }
        let o = ex.run(setup_command);
        assert!(
            observed(&o).contains(
                "--metallb-config values/metallb-config.yaml given, collaterals names no such file"
            ),
            "{o:?}"
        );
        // Without the switch setup.sh applies its default file, which nothing here reads.
        ex.splice(
            "site-def.yaml",
            " --metallb-config values/metallb-config.yaml",
            "",
        );
        let o = ex.run(setup_command);
        assert!(matches!(o, Outcome::Fail { .. }), "{o:?}");
        assert!(
            observed(&o).contains(
                "--metallb-config omitted and collaterals names no file: setup.sh applies its default values/metallb-config.yaml unchecked"
            ),
            "{o:?}"
        );
    }

    /// A VIP annotation MetalLB would refuse is the VIP rows' finding: the setup
    /// environment row still reports its own, a missing variable.
    #[test]
    fn a_refused_vip_does_not_hide_a_missing_setup_variable() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "    NICO_DPF_DPU_INTERFACE: ens1f0np0\n",
            "",
        );
        ex.splice(
            CORE,
            "metallb.universe.tf/loadBalancerIPs: 10.10.126.202\n",
            "metallb.universe.tf/loadBalancerIPs: nonsense\n",
        );
        let o = ex.run(setup_env);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. } if observed.contains("NICO_DPF_DPU_INTERFACE not set")),
            "{o:?}"
        );
    }

    /// A plain-NIC site builds no ISO: a stale or broken CP-DPU yaml it still names stops
    /// none of the checks that are not about it.
    #[test]
    fn a_no_dpu_site_does_not_read_the_cp_dpu_yaml_in_the_other_checks() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "  dpu-in-the-site-controllers: BF3 DPU in DPU mode\n",
            "  dpu-in-the-site-controllers: no DPU\n",
        );
        ex.splice(
            "control-plane-dpu/site.yaml",
            "bgpAsnStart: 4244766860",
            "bgpAsnStart: [",
        );
        for (name, check) in [
            ("prefixes", prefixes as fn(&Ctx) -> eyre::Result<Outcome>),
            ("agreement", agreement),
            ("toml_rules", toml_rules),
        ] {
            let o = ex.try_run(check);
            assert!(o.is_ok(), "{name}: {o:?}");
        }
    }

    /// A plain-NIC site states no CP-DPU yaml, so the plan's service VIP prefix joins the
    /// matrix itself: a Core network over it is an overlap.
    #[test]
    fn the_service_vip_prefix_is_in_the_matrix_without_a_cp_dpu_yaml() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "  dpu-in-the-site-controllers: BF3 DPU in DPU mode\n",
            "  dpu-in-the-site-controllers: no DPU\n",
        );
        ex.splice(
            CORE,
            "      [networks.admin]\n",
            "      [networks.extra]\n      type = \"underlay\"\n      prefix = \"10.10.126.192/27\"\n      gateway = \"10.10.126.193\"\n      mtu = 1500\n      reserve_first = 1\n\n      [networks.admin]\n",
        );
        let o = ex.run(prefixes);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("10.10.126.192/27") && observed.contains("forgeServiceVipPrefix")),
            "{o:?}"
        );
    }

    /// A MetalLB pool is checked against the service VIP prefix of its family: an IPv6 pool
    /// fails while `forgeServiceVipPrefixV6` is absent and passes inside it.
    #[test]
    fn an_ipv6_metallb_pool_needs_the_ipv6_service_prefix() {
        const POOL_V6: &str = "---\napiVersion: metallb.io/v1beta1\nkind: IPAddressPool\nmetadata:\n  name: vip-pool-v6\n  namespace: metallb-system\nspec:\n  addresses:\n    - fd00:10:10:126::/120\n";
        let ex = Example::new();
        ex.splice(
            "helm-prereqs/values/metallb-config.yaml",
            "---\napiVersion: metallb.io/v1beta2\nkind: BGPPeer\n",
            &format!("{POOL_V6}---\napiVersion: metallb.io/v1beta2\nkind: BGPPeer\n"),
        );
        let o = ex.run(prefixes);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("IPAddressPool vip-pool-v6 fd00:10:10:126::/120 (metallb-config.yaml) is IPv6 while forgeServiceVipPrefixV6 is absent")),
            "{o:?}"
        );
        ex.splice(
            "site-def.yaml",
            "  # forgeServiceVipPrefixV6: fd00:10:10:126::/64",
            "  forgeServiceVipPrefixV6: fd00:10:10:126::/64",
        );
        let o = ex.run(prefixes);
        assert!(matches!(&o, Outcome::Pass(_)), "{o:?}");
        ex.splice(
            "site-def.yaml",
            "  forgeServiceVipPrefixV6: fd00:10:10:126::/64",
            "  forgeServiceVipPrefixV6: fd00:10:10:127::/64",
        );
        let o = ex.run(prefixes);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("IPAddressPool vip-pool-v6 fd00:10:10:126::/120 (metallb-config.yaml) outside forgeServiceVipPrefixV6 fd00:10:10:127::/64")),
            "{o:?}"
        );
    }

    /// The managed loopback pool is compared by the addresses it hands out: a prefix and the
    /// range covering the same addresses agree, a range one address short does not.
    #[test]
    fn the_loopback_pool_is_compared_by_its_addresses() {
        let ex = Example::new();
        ex.splice(
            CORE,
            "prefix = \"10.10.62.0/24\"",
            "ranges = [{ start = \"10.10.62.0\", end = \"10.10.62.255\" }]",
        );
        let o = ex.run(agreement);
        assert!(
            !matches!(&o, Outcome::Fail { observed, .. } if observed.contains("dpuLoopback")),
            "{o:?}"
        );
        ex.splice(CORE, "end = \"10.10.62.255\"", "end = \"10.10.62.254\"");
        let o = ex.run(agreement);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("network.pools.dpuLoopback 10.10.62.0-10.10.62.255 vs nico-core.yaml [pools.lo-ip] addresses 10.10.62.0-10.10.62.254")),
            "{o:?}"
        );
    }

    /// A lone admin table that matches the planned IPv6 prefix on no key is compared on
    /// `prefix_v6`, so a different IPv6 prefix there is a mismatch, not a dropped pair.
    #[test]
    fn a_lone_ipv6_admin_table_is_compared_on_prefix_v6() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "admin:           { prefix: 10.10.60.0/24, gateway: 10.10.60.1, mtu: 9000 }",
            "admin:           { prefix: 'fd00:60::/64', gateway: 'fd00:60::1', mtu: 9000 }",
        );
        ex.splice(
            CORE,
            "      prefix = \"10.10.60.0/24\"\n      gateway = \"10.10.60.1\"\n      mtu = 9000\n",
            "      prefix_v6 = \"fd00:61::/64\"\n      mtu = 9000\n",
        );
        let o = ex.run(agreement);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("fd00:61::/64") && observed.contains("segments.admin")),
            "{o:?}"
        );
    }

    /// An IPv6 hostInband segment is compared with its table's `prefix_v6`, where Core
    /// states it, not with the IPv4 `prefix`.
    #[test]
    fn an_ipv6_host_inband_segment_is_compared_with_prefix_v6() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "prefix: 10.10.72.0/23, gateway: 10.10.72.1",
            "prefix: fd00:10:10:72::/64, gateway: 10.10.72.1",
        );
        ex.splice(
            CORE,
            "      prefix = \"10.10.72.0/23\"\n      gateway = \"10.10.72.1\"\n",
            "      prefix = \"10.10.72.0/23\"\n      prefix_v6 = \"fd00:10:10:72::/64\"\n      gateway = \"10.10.72.1\"\n",
        );
        let o = ex.run(agreement);
        assert!(
            !matches!(&o, Outcome::Fail { observed, .. } if observed.contains("hostInband[rack1].prefix")),
            "{o:?}"
        );
    }

    /// A planned BMC segment joins the matrix when no collateral states its prefix: a Core
    /// network over it is an overlap.
    #[test]
    fn a_core_network_over_a_planned_bmc_segment_is_an_overlap() {
        let ex = Example::new();
        ex.splice(
            CORE,
            "      [networks.admin]\n",
            "      [networks.extra]\n      type = \"underlay\"\n      prefix = \"10.10.250.0/24\"\n      gateway = \"10.10.250.1\"\n      mtu = 1500\n      reserve_first = 1\n\n      [networks.admin]\n",
        );
        let o = ex.run(prefixes);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("segments.managedHostBmc[dc1-m01-ipmitor-01] 10.10.250.0/25")),
            "{o:?}"
        );
    }

    /// A hostInband segment planned as an IPv6 prefix is declared by its table's
    /// `prefix_v6`: the type carries to that entry, so the pair is one network, and the
    /// table's IPv4 gateway is not held against the planned IPv6 one.
    #[test]
    fn a_tables_prefix_v6_declares_the_planned_ipv6_segment() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "{ name: rack1, prefix: 10.10.72.0/23, gateway: 10.10.72.1, mtu: 9000 }",
            "{ name: rack1, prefix: \"fd00:10:10:72::/64\", gateway: \"fd00:10:10:72::1\", mtu: 9000 }",
        );
        ex.splice(
            CORE,
            "      prefix = \"10.10.72.0/23\"\n",
            "      prefix = \"10.10.72.0/23\"\n      prefix_v6 = \"fd00:10:10:72::/64\"\n",
        );
        let o = ex.run(prefixes);
        assert!(
            !observed(&o).contains("segments.hostInband[rack1] fd00:10:10:72::/64"),
            "{o:?}"
        );
        let o = ex.run(agreement);
        assert!(!observed(&o).contains("hostInband[rack1].gateway"), "{o:?}");
    }

    /// A Core network inside the planned overlay space is an overlap: the overlay prefixes
    /// join the matrix, the TOML's mirror of them does not.
    #[test]
    fn a_core_network_inside_the_overlay_space_is_an_overlap() {
        let ex = Example::new();
        ex.splice(
            CORE,
            "      [networks.admin]\n",
            "      [networks.extra]\n      type = \"underlay\"\n      prefix = \"10.10.64.0/24\"\n      gateway = \"10.10.64.1\"\n      mtu = 1500\n      reserve_first = 1\n\n      [networks.admin]\n",
        );
        let o = ex.run(prefixes);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("forgeOverlayPrefixes[0] 10.10.64.0/22")
                    && observed.contains("[networks.extra]")),
            "{o:?}"
        );
    }

    /// `[pools.vpc-dpu-lo]` written as a prefix inside the planned VPC VRF loopback prefix,
    /// clear of the controllers' addresses, agrees with the plan and is no overlap; one
    /// covering a controller's address is held to it by the pools row.
    #[test]
    fn a_vpc_loopback_prefix_inside_the_plan_is_accepted() {
        let ex = Example::new();
        ex.splice(
            CORE,
            "ranges = [{ start = \"10.10.255.3\", end = \"10.10.255.255\" }]",
            "prefix = \"10.10.255.128/25\"",
        );
        // The pool is read once `fnn.use_vpc_vrf_loopback` is on.
        ex.splice(
            CORE,
            "      [fnn.admin_vpc]\n",
            "      [fnn]\n      use_vpc_vrf_loopback = true\n\n      [fnn.admin_vpc]\n",
        );
        for check in [agreement, prefixes, pools] {
            let o = ex.run(check);
            assert!(!observed(&o).contains("vpc-dpu-lo"), "{o:?}");
        }
        ex.splice(
            CORE,
            "prefix = \"10.10.255.128/25\"",
            "prefix = \"10.10.255.0/24\"",
        );
        let o = ex.run(pools);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. } if observed.contains("[pools.vpc-dpu-lo] hands out")),
            "{o:?}"
        );
    }

    /// A Core table of another type at exactly a planned segment's prefix declares another
    /// network, not the segment: the pair is an overlap.
    #[test]
    fn a_core_table_of_another_type_at_a_planned_prefix_is_an_overlap() {
        let ex = Example::new();
        ex.splice(
            CORE,
            "      [networks.admin]\n",
            "      [networks.extra]\n      type = \"underlay\"\n      prefix = \"10.10.250.0/25\"\n      gateway = \"10.10.250.1\"\n      mtu = 1500\n      reserve_first = 1\n\n      [networks.admin]\n",
        );
        let o = ex.run(prefixes);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("segments.managedHostBmc[dc1-m01-ipmitor-01] 10.10.250.0/25")
                    && observed.contains("[networks.extra]")),
            "{o:?}"
        );
    }

    /// `[pools.lo-ip]` written as ranges is held against every other network, as a prefix
    /// is: a range inside the admin segment is an overlap.
    #[test]
    fn a_loopback_range_inside_another_network_is_an_overlap() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "    dpuLoopback: { prefix: 10.10.62.0/24 }",
            "",
        );
        ex.splice(
            CORE,
            "prefix = \"10.10.62.0/24\"",
            "ranges = [{ start = \"10.10.60.20\", end = \"10.10.60.180\" }]",
        );
        let o = ex.run(prefixes);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("[pools.lo-ip] range 10.10.60.20-10.10.60.180 (nico-core.yaml) overlaps [networks.admin] 10.10.60.0/24")),
            "{o:?}"
        );
    }

    /// The managed loopback pool may use the controllers' loopback prefix beyond the
    /// addresses the ISO builder gives them: clear of those, the pair is no overlap; over
    /// one of them it is.
    #[test]
    fn a_loopback_pool_in_unreserved_controller_space_is_no_overlap() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "dpuLoopback: { prefix: 10.10.62.0/24 }",
            "dpuLoopback: { prefix: 10.10.63.160/27 }",
        );
        ex.splice(
            CORE,
            "prefix = \"10.10.62.0/24\"",
            "prefix = \"10.10.63.160/27\"",
        );
        let o = ex.run(prefixes);
        assert!(matches!(&o, Outcome::Pass(_)), "{o:?}");
        ex.splice(
            CORE,
            "prefix = \"10.10.63.160/27\"",
            "prefix = \"10.10.63.128/27\"",
        );
        let o = ex.run(prefixes);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. } if observed.contains("[pools.lo-ip] 10.10.63.128/27")),
            "{o:?}"
        );
    }

    /// `[pools.vpc-dpu-lo]` written as ranges must lie inside the planned VPC VRF loopback
    /// prefix; the example's range, clear of the controllers' addresses, passes.
    #[test]
    fn a_vpc_loopback_range_outside_the_planned_prefix_fails() {
        let ex = Example::new();
        assert!(matches!(ex.run(prefixes), Outcome::Pass(_)));
        ex.splice(
            CORE,
            "start = \"10.10.255.3\", end = \"10.10.255.255\"",
            "start = \"10.10.254.3\", end = \"10.10.254.255\"",
        );
        let o = ex.run(prefixes);
        assert!(
            matches!(&o, Outcome::Fail { observed, .. }
                if observed.contains("[pools.vpc-dpu-lo] range 10.10.254.3-10.10.254.255 (nico-core.yaml) outside network.fnn.vpcVrfLoopbackPrefix 10.10.255.0/24")),
            "{o:?}"
        );
    }

    /// The DPU generation the Helm row reads comes from the Core values and the fleet, not
    /// the CP-DPU yaml: a broken yaml is its own rows' finding.
    #[test]
    fn the_helm_row_reads_the_dpu_generation_without_the_cp_dpu_yaml() {
        let ex = Example::new();
        ex.splice(
            "control-plane-dpu/site.yaml",
            "bgpAsnStart: 4244766860",
            "bgpAsnStart: [",
        );
        let o = ex.try_run(helm_prereqs_rules);
        assert!(o.is_ok(), "{o:?}");
    }

    /// An entry the gate read from `setup.command` is not a pin: the reader, which reads
    /// the command plus the files and variables, refines it. The example's command gives
    /// `No pipeline`; `NICO_SERVICEMONITORS` in `setup.env` makes the reader say
    /// `External stack`, and the row passes.
    #[test]
    fn a_command_implied_entry_is_refined_by_the_reader() {
        let ex = Example::new();
        ex.splice(
            "site-def.yaml",
            "    KUBECONFIG: ~/.kube/site1\n",
            "    KUBECONFIG: ~/.kube/site1\n    NICO_SERVICEMONITORS: \"true\"\n",
        );
        ex.splice(
            "site-def.yaml",
            "  observability: No pipeline",
            "  # observability: No pipeline",
        );
        let site_def = ex.path("site-def.yaml");
        let sd = crate::sitedef::load(&site_def).unwrap();
        let dec = crate::gate::effective_decisions(&sd, crate::register::Register::builtin());
        assert_eq!(
            dec.values.get("observability").map(Vec::as_slice),
            Some(&["No pipeline".to_string()][..])
        );
        assert_eq!(
            dec.implied_by.get("observability").map(String::as_str),
            Some("setup.command")
        );
        let derived = ex
            .derive()
            .into_iter()
            .find(|(i, _)| i == "observability")
            .map(|(_, d)| d)
            .expect("derived");
        assert_eq!(
            derived,
            crate::derived::Derived::Value(vec!["External stack".to_string()])
        );
        let o = ex.run(derived_decisions);
        assert!(matches!(o, Outcome::Pass(_)), "{o:?}");
    }

    #[test]
    fn derived_outcomes() {
        run_cases(
            derived_decisions,
            &[
                Case {
                    name: "a pin the files contradict fails naming what they say",
                    splices: &[
                        ("site-def.yaml", "generation: BF3 }", "generation: BF4 }"),
                        (
                            "site-def.yaml",
                            "  build-host: Yes\n",
                            "  build-host: Yes\n  managed-host-dpu-generation: BF4 generic\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "managed-host-dpu-generation: pinned BF4 generic, files say BF3",
                    ],
                },
                Case {
                    name: "the example agrees with its files",
                    splices: &[],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["44 derived"],
                },
                Case {
                    name: "an RMS chart variable set from a shell expression leaves both chart sources open",
                    splices: &[
                        (
                            "site-def.yaml",
                            "optional-components: [REST group]",
                            "optional-components: [REST group, RMS]",
                        ),
                        ("site-def.yaml", " --skip-rms", ""),
                        (
                            "site-def.yaml",
                            "command: ./setup.sh",
                            "command: NICO_RMS_CHART=\"${SITE_RMS_CHART:-}\" ./setup.sh",
                        ),
                        (
                            "site-def.yaml",
                            "  build-host: Yes\n",
                            "  build-host: Yes\n  rms-chart-source: Pinned submodule\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &[],
                },
                Case {
                    name: "an RMS chart variable set to a path pins the local chart",
                    splices: &[
                        (
                            "site-def.yaml",
                            "optional-components: [REST group]",
                            "optional-components: [REST group, RMS]",
                        ),
                        ("site-def.yaml", " --skip-rms", ""),
                        (
                            "site-def.yaml",
                            "command: ./setup.sh",
                            "command: NICO_RMS_CHART=/opt/charts/rms ./setup.sh",
                        ),
                        (
                            "site-def.yaml",
                            "  build-host: Yes\n",
                            "  build-host: Yes\n  rms-chart-source: Pinned submodule\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "rms-chart-source: pinned Pinned submodule, files say Local chart path",
                    ],
                },
                Case {
                    name: "dpf pinned Skip against the example command fails naming both",
                    splices: &[("site-def.yaml", "  # dpf: Install ", "  dpf: Skip ")],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["dpf: pinned Skip, files say Install"],
                },
                Case {
                    name: "credential-store pinned to what the TOML holds passes",
                    splices: &[(
                        "site-def.yaml",
                        "  # credential-store: Vault KV ",
                        "  credential-store: Vault KV ",
                    )],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["all agree"],
                },
                Case {
                    name: "a command that does not run setup.sh leaves its entries ambiguous",
                    splices: &[(
                        "site-def.yaml",
                        "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                        "command: python3 tools/deploy.py --site dc1",
                    )],
                    want: |o| matches!(o, Outcome::Warn { .. }),
                    observed_has: &[
                        "dpf: Install | Skip",
                        "dpu-agent-bootstrap-ca-dpf-provisioned: legacy_download if installed, else Not applicable",
                    ],
                },
                Case {
                    name: "with DPF undecided a BF4 fleet's generation pin is held to the deployments the TOML names",
                    splices: &[
                        (
                            "site-def.yaml",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                            "command: python3 tools/deploy.py --site dc1",
                        ),
                        (
                            "site-def.yaml",
                            "dpu: { model: BlueField-3 B3220, generation: BF3 }",
                            "dpu: { model: BlueField-4 B4220, generation: BF4 }",
                        ),
                        (
                            "site-def.yaml",
                            "  optional-components: [REST group]",
                            "  managed-host-dpu-generation: BF3",
                        ),
                        (
                            CORE,
                            "      [secrets]\n",
                            "      [dpf.deployments.bf3]\n      bfb_url = \"http://x/bf3.bfb\"\n\n      [dpf.deployments.bf4_generic]\n      bluefield_software = \"x\"\n\n      [secrets]\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &[
                        "managed-host-dpu-generation: pinned BF3, files say BF3 + BF4 generic if installed, else Not applicable",
                    ],
                },
                Case {
                    name: "with DPF undecided a BF3 fleet may pin BF3, the path without DPF installing it",
                    splices: &[
                        (
                            "site-def.yaml",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                            "command: python3 tools/deploy.py --site dc1",
                        ),
                        (
                            "site-def.yaml",
                            "  optional-components: [REST group]",
                            "  managed-host-dpu-generation: BF3",
                        ),
                        (
                            CORE,
                            "      [secrets]\n",
                            "      [dpf.deployments.bf3]\n      bfb_url = \"http://x/bf3.bfb\"\n\n      [dpf.deployments.bf4_generic]\n      bluefield_software = \"x\"\n\n      [secrets]\n",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &["44 derived"],
                },
                Case {
                    name: "with DPF undecided a BF4 fleet's Not applicable generation pin stands",
                    splices: &[
                        (
                            "site-def.yaml",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                            "command: python3 tools/deploy.py --site dc1",
                        ),
                        (
                            "site-def.yaml",
                            "dpu: { model: BlueField-3 B3220, generation: BF3 }",
                            "dpu: { model: BlueField-4 B4220, generation: BF4 }",
                        ),
                        (
                            "site-def.yaml",
                            "  optional-components: [REST group]",
                            "  managed-host-dpu-generation: Not applicable",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &["44 derived"],
                },
                Case {
                    name: "another deployer with local REST off accepts any REST auth pin",
                    splices: &[
                        (
                            "site-def.yaml",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                            "command: python3 tools/deploy.py --site dc1",
                        ),
                        (
                            "site-def.yaml",
                            "  optional-components: [REST group]",
                            "  rest-api-auth: Generic OIDC issuers",
                        ),
                        (
                            "helm-prereqs/values.yaml",
                            "rest:\n  enabled: true\n",
                            "rest:\n  enabled: false\n",
                        ),
                    ],
                    want: |o| !matches!(o, Outcome::Fail { .. }),
                    observed_has: &["44 derived"],
                },
                Case {
                    name: "an external RMS satisfies an RMS pin in the components with --skip-rms",
                    splices: &[
                        (
                            "site-def.yaml",
                            "  optional-components: [REST group]",
                            "  optional-components: [REST group, RMS]",
                        ),
                        (
                            CORE,
                            "  hostname: api.site1.dc1.example.net   # the API's external name; the TLS SAN and API URLs carry it\n",
                            "  hostname: api.site1.dc1.example.net\n  rms:\n    apiUrl: https://rms.site1.dc1.example.net\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["44 derived"],
                },
                Case {
                    name: "a multi-select pin that lacks what the files select fails",
                    splices: &[
                        (
                            "site-def.yaml",
                            "command: ./setup.sh -y --core-values values/nico-core.yaml --metallb-config values/metallb-config.yaml --skip-rms",
                            "command: python3 tools/deploy.py --site dc1",
                        ),
                        (
                            CORE,
                            "      [secrets]\n",
                            "      [tracing]\n      enabled = true\n\n      [secrets]\n",
                        ),
                    ],
                    want: |o| matches!(o, Outcome::Fail { .. }),
                    observed_has: &["optional-components: pinned REST group, files select Tracing"],
                },
                Case {
                    name: "no [secrets] table reads credential-store as Vault KV, Core's default, and passes",
                    splices: &[(
                        CORE,
                        "      [secrets]\n      backends = [\"vault\"]\n      writer = \"vault\"\n",
                        "",
                    )],
                    want: |o| matches!(o, Outcome::Pass(_)),
                    observed_has: &["all agree"],
                },
            ],
        );
    }
}
