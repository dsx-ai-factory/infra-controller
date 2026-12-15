# IPv6 Customer Guide

Use this guide to plan and verify IPv6 for Forge Native Networking (FNN) and
Flat VPCs. Ethernet Virtualizer (ETV) IPv6 is excluded. Start with dual-stack
networking unless the individual IPv6-only path below meets your requirements.

This guide describes the implementation on the development branch for the
[2.6 documentation work](https://github.com/dsx-ai-factory/infra-controller/issues/2411).
Merged code is not a promise of inclusion in an installed release. Compare your
Core, REST, DPU-agent, DHCP, and chart builds with the
[release notes](../../../fern/changelog/overview.mdx) before enabling a feature.
The [v2.4 release notes](../../../fern/changelog/2026-12-01.mdx) classify IPv6-only
FNN admin overlays and opt-in IPv6 metadata transport as Beta; this guide does
not promote those features to general availability.

## Feature Matrix

“Implemented” means the development branch contains the path. Each row's
prerequisites still apply, including validation on your deployed fabric and HBN.

| Path | Implemented behavior | Boundary / prerequisites |
|---|---|---|
| FNN tenant, stateful | Dual-stack or IPv6-only host-facing interfaces; DHCPv6 address and RA default route | Routed interface: DPU owns first address of a `/127`; guest gets second address as a `/128` binding |
| FNN tenant, SLAAC | Per-VPC SLAAC; a `/64` per VPC-prefix-backed interface; options-only DHCPv6 | Select at VPC creation; immutable; NICo tenant RA requires routed `/64` interfaces |
| FNN admin | IPv4-only, dual-stack, or IPv6-only host-facing overlay; stateful DHCPv6 and separate admin RA | Configure FNN admin VPC and compatible Core/agents; admin SLAAC is disabled |
| Flat / zero-DPU | IPv6 allocation on physical `HostInband` segments, including dual-stack | Operator supplies fabric routing, RA/default route, reachability and isolation; site Kea serves DHCPv6 |
| ETV | Outside IPv6 support scope | Do not provision IPv6 ETV Subnets or carry incompatible IPv6 segments through a virtualization-type change |
| FNN underlay | IPv6 loopbacks, IPv6-unicast routes and host-route leaks | Retain IPv4 router IDs, loopbacks and VXLAN tunnel endpoints; fabric return routes are required |
| DNS | Inventory-derived AAAA and unambiguous PTR answers; IPv6 DNS transport when configured | Live forward domain and recorded address; VPC-prefix-generated tenant segments have no subdomain and publish no instance records |
| Resolver delivery | DPU DHCPv6 option 23 and routed FNN RA RDNSS; site Kea option 23 | IPv6 recursive resolver must be present and reachable; guest selects between DNS sources |
| Core dependencies | IPv6 literals and DNS names for PostgreSQL, Vault and OpenTelemetry | Configure reachable listeners, TLS and actual service operations; DNS resolution alone is insufficient |
| NTP | Core accepts IPv4 and IPv6 site NTP servers; DPU-local DHCPv6 option 56 | Site Kea6 uses its separate `dhcp.v6NtpServers` value; BMC IPv6 acceptance depends on firmware |
| IPv6 boot | Site DHCPv6 boot URL and embedded iPXE IPv6 paths | Opt-in Kea deployment, relay identity and platform-specific firmware qualification |
| Metadata | IPv6 address data and opt-in IPv6 FMDS transport | Address reporting and transport are separate; listeners, network and reply routes must all be configured |
| Entire site without IPv4 | Not established by the rows above | Follow [IPv6-only site work](https://github.com/dsx-ai-factory/infra-controller/issues/6980); do not remove IPv4 transport prerequisites |
| Spectrum-X DPA / cluster interconnect | Outside this guide's IPv6 scope | [IPv6 support boundary remains tracked separately](https://github.com/dsx-ai-factory/infra-controller/issues/5404) |

For exact RA flags, supported interface shapes, resolver refresh behavior and
withdrawal lifetimes, see
[Tenant IPv6 Addressing and Router Advertisements](../../dpu-management/dpu_configuration.md#tenant-ipv6-addressing-and-router-advertisements).
Stretched L2 and SVI interfaces do not gain tenant RA from this feature.

## Dual-Stack Walkthrough

### 1. Prepare the site

Have the operator establish an FNN site and a routed tenant network using
[VPC Network Virtualization](../vpc/vpc_network_virtualization.md) and
[Tenant Connectivity and Shared Services](../vpc/tenant_connectivity.md).
Retain the existing IPv4 infrastructure. Prepare IPv6 fabric routes in both
directions and select a routing profile that permits the required traffic.
Do not infer external connectivity from an allocated address or `Ready` status.
Use an IPv6-capable path MTU of at least 1280 bytes and preserve ICMPv6 neighbor
discovery, router advertisements and Packet Too Big messages, plus the DHCPv6
UDP 546/547 traffic required on each client/relay path. Review
[IPv6 NSG rules](network_security_groups.md) separately from IPv4 rules.
For control-plane endpoints, follow
[IPv6 Connections from Core to Dependencies](../../provisioning/ip-and-network-configuration.md#35-ipv6-connections-from-core-to-dependencies).

Upgrade eligible DPU agents before enabling tenant IPv6. Core feature discovery
alone does not prove the hosting agent supports RA and the `/127` link contract.
Do not roll back to an incompatible agent while tenant IPv6 is enabled.

Provide reachable IPv6 recursive resolvers. Follow
[DNS configuration](../../configuration/dns.md#resolvers-handed-to-hosts), including
Unbound listeners and client access rules before exposing IPv6 Service VIPs.
An IPv6 Service does not assign IPv6 networking to its pods. Verify DNS over
both UDP and TCP from the managed network before advertising the resolver.

For physical OOB or Flat clients, enable the separate, opt-in site DHCPv6
workload following [Deploy DHCPv6](../../provisioning/dhcpv6-deployment.md).
Configure relay routing, a stable site-unique server identifier, known client
MACs, and the documented relay link-address selection. The relay must supply a
usable Ethernet MAC in option 79, or the client must use an Ethernet DUID-LL or
DUID-LLT. DUID-EN/UUID clients without usable option 79 are dropped before Core
discovery. A valid client DUID is required even when option 79 supplies the MAC.
The DPU-local tenant
DHCPv6 path receives preallocated bindings from Core and does not require
turning on the site Kea6 workload.

### 2. Create a stateful FNN VPC and both prefix families

Use the tenant REST API and your normal authenticated request workflow. Paths
below are relative to `/v2/org/{org}/nico`; replace `{org}` and example IDs with
your organization and returned resource IDs. The
[REST API reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/rest-api/openapi/spec.yaml)
is the complete request contract; the examples show the networking inputs.

Create the VPC with `POST /vpc`. Supply the selected Site ID:

```json
{
  "name": "dual-stack-example",
  "siteId": "72771e6a-6f5e-4de4-a5b9-1266c4197811",
  "networkVirtualizationType": "FNN",
  "slaacEnabled": false
}
```

Wait for the VPC to become `Ready` before creating VPC Prefixes; the prefix
request returns HTTP 400 while the VPC is not ready.

Have a Ready IPv4 IP Block and a Ready IPv6 IP Block allocated to the tenant at
the same Site. Create one VPC Prefix from each using `POST /vpc-prefix`.
For example, send the following twice, changing the name, IP Block ID and
`prefixLength` for the second request:

| Request | `name` | `ipBlockId` | `prefixLength` |
|---|---|---|---|
| IPv4 | `example-v4` | Ready IPv4 IP Block ID | `24` |
| IPv6 | `example-v6` | Ready IPv6 IP Block ID | `56` |

```json
{
  "name": "example-v6",
  "vpcId": "5e28ad7c-5fb7-46d6-a28a-fc0ba6fdc4a3",
  "ipBlockId": "8c1d1a06-90a2-4863-8ee1-6029265b9f0a",
  "prefixLength": 56
}
```

Each block must contain space for the requested prefix. Wait for both prefixes
to become `Ready`. These VPC prefixes are allocation pools, not the per-interface
link prefixes: stateful FNN carves IPv4 `/31` and IPv6 `/127` links from them.
An IPv6 VPC Prefix does not by itself add IPv6 to every instance interface.

### 3. Request both families on the instance interface

Create an instance with `POST /instance`, using your normal machine or
instance-type, OS, tenant and SSH-key inputs. Set the instance's top-level
`vpcId` to the new VPC and use this `interfaces` value:

```json
[
  {
    "vpcId": "5e28ad7c-5fb7-46d6-a28a-fc0ba6fdc4a3",
    "ipFamilies": ["IPv4", "IPv6"],
    "isPhysical": true
  }
]
```

This asks Core to select a prefix of each family from that VPC for one physical
interface. With this selector, `ipFamilies` is required and cannot be empty.
Do not also specify `subnetId`, `vpcPrefixId`, or `ipAddress` on that interface.
Using `vpcPrefixId` instead explicitly selects one prefix and does not accept
`ipFamilies`. Wait for the instance and its network configuration to converge.

Enable DHCPv4, DHCPv6 and IPv6 RA acceptance on the selected guest interface.
The stateful guest should acquire one address of each family and learn its IPv6
default route through RA. DHCPv6 alone does not deliver the default route.
Check the guest's addresses, routes, DNS configuration and connectivity to a
known reachable peer in each family. Compare the observed IPv6 address with the
instance's reported address, and verify the IPv6 return path from the peer.

### 4. Verify DNS and lifecycle behavior

The VPC-prefix-generated tenant segments in this walkthrough have no DNS
subdomain. NICo therefore publishes no instance A, AAAA or PTR records for these
tenant addresses. A host's managed name can resolve to its **admin** address;
that answer does not verify tenant-address publication. If workloads need names
for these tenant addresses, arrange them through your organization's DNS
workflow separately; the requests above do not create those records.

Verify the guest can resolve an existing service name through the recursive
resolver. To check NICo's own AAAA/PTR publication, use a recorded physical
primary-interface or BMC IPv6 address with a live forward domain, and compare
the returned address with that interface's inventory. Check authoritative
answers against `nico-dns` when diagnosing missing records. Verify IPv6 DNS
transport over both UDP and TCP; an AAAA answer over IPv4 proves record content
only. See [Reverse DNS](#reverse-dns) for forwarding and publication conditions.

Before adopting the setup for workloads, reboot a representative guest and
verify reacquisition, default routing, DNS and reachability. After releasing
the instance through the supported instance-deletion workflow, verify its
tenant address ownership is released. Physical host/BMC DNS records belong to
managed inventory and can remain after a tenant instance is deleted. DNS cleanup
checks apply only to records owned by the resource being removed, allowing for
applicable cache lifetimes. Check DPU convergence and RA withdrawal or expiry
as well. Release instances
before deleting their VPC Prefixes and VPC; do not remove a prefix underneath
an active interface.

## SLAAC and Address Tracking

For FNN tenant SLAAC, create a separate VPC with `slaacEnabled: true`. This
choice is immutable, supported only for FNN, and defaults to false. REST checks
`vpcSlaac` in the Site's stored configuration inventory; missing or false
capability returns HTTP 412 and can lag a Core rollout. This check does not
verify agents. Use an IPv6 VPC Prefix large enough to carve `/64` interfaces;
the REST allocation range is `/8` through `/63` for a SLAAC VPC, compared with
`/8` through `/126` for stateful IPv6. Configure the guest to accept SLAAC and RA.
DHCPv6 provides options rather than a tracked tenant address. Verify the reported
prefix as well as the actual guest address.

SLAAC connectivity does **not** require EUI-64. Recording a physical client's
computed SLAAC address is a separate site-DHCP feature:

- `infer_slaac_eui64_addresses` defaults to `false` on network segments. A
  stateless DHCPv6 request can return options without recording an inferred
  address, publishing inferred AAAA/PTR records, or copying an inferred address
  into a zero-DPU instance.
- Enable inference only for clients known to use modified EUI-64, on an eligible
  non-reserved segment with exactly one IPv6 `/64`. RFC 7217 stable identifiers
  and RFC 8981 temporary addresses cannot be derived from the client's MAC.
- The setting is applied at segment creation. Editing a seeded definition and
  restarting Core does not change an existing segment or remove old inferred
  rows. Use stateful DHCPv6 when a recorded address is required; do not expect
  the inference flag to discover a guest's privacy address.

See the [inference change](https://github.com/dsx-ai-factory/infra-controller/pull/4807)
and [address allocation lifetime](../../provisioning/expected-machine-interfaces.md#address-allocation-lifetime).

## Flat and Admin Networks

For Flat, follow [Flat VPCs and Zero-DPU Hosts](../vpc/flat_vpcs_zero_dpu.md):
register the physical NICs, prepare `HostInband` segments and select `FLAT`
explicitly. Define both prefix families for dual-stack physical addressing and
use the Flat `autoNetwork` workflow rather than the FNN VPC Prefix walkthrough.
NICo resolves instance interfaces from the host inventory. The operator must
provide IPv6 RA, routes, isolation and firewall enforcement on the physical
network; storing a Flat VPC NSG does not install DPU enforcement.

For FNN admin dual-stack, declare the new admin network with an IPv4 `prefix`,
IPv4 `gateway`, and IPv6 `prefix_v6` using
[Initial Network Configuration](../../provisioning/ip-and-network-configuration.md#initial-network-configuration).
An optional `dhcpv6_link_address` is an exact relay selector, not an IPv6 gateway.
The same page documents the separate IPv6-only admin shape and its stateful RA.
Existing seeded definitions are not updated by editing TOML and restarting.
To extend an existing BMC underlay, use
[Add IPv6 to an Existing BMC Underlay](../../provisioning/dhcpv6-deployment.md#add-ipv6-to-an-existing-bmc-underlay);
do not create an overlapping replacement segment.

## Reverse DNS

NICo publishes IPv6 PTR answers from recorded addresses with a single owner and
a live forward domain. An overlay instance address whose segment has a DNS
subdomain points to its instance name; physical host/BMC addresses point to the
host naming strategy's name. A
`host_inband` instance shares the host interface's ownership rather than
publishing a second instance record. A segment without a subdomain supplies no
DNS domain for its machine interfaces or instances, and overlapping ownership
suppresses PTR answers. The FNN
VPC-prefix allocator creates tenant segments without a subdomain, including for
the REST walkthrough above, so those tenant addresses have no instance PTR or
forward records. This differs from the managed host's admin/BMC records.

IPv6 reverse names use reversed hexadecimal nibbles under `ip6.arpa`.
NICo creates stored reverse zones for nonzero prefix lengths divisible by four,
but an unaligned prefix can still produce a PTR answer when a query reaches
NICo. Configure recursive-resolver **forwarding**, not reverse-zone delegation:
`nico-dns` returns `REFUSED` for reverse SOA and unpublished PTR queries.
Address publication, transport and zone authority are separate contracts.
For naming, cache lifetimes and deletion behavior, use the canonical
[DNS reference](../../configuration/dns.md#reverse-dns).

## Limitations and 2.6 Planning

The [2.6 customer-guide issue](https://github.com/dsx-ai-factory/infra-controller/issues/2411)
tracks this documentation. Its admin-overlay dependency
[#2399](https://github.com/dsx-ai-factory/infra-controller/issues/2399) and
resolver-delivery dependency
[#2644](https://github.com/dsx-ai-factory/infra-controller/issues/2644) are closed.
Resolver delivery uses both DHCPv6 option 23 and routed FNN RDNSS; guest policy
determines precedence. A tenant DHCP Option Set can replace option 23 in
applicable instance states but does not replace the agent's RDNSS list.

Treat the following as verification or development boundaries, not promises
that every item ships in 2.6:

- [End-to-end IPv6](https://github.com/dsx-ai-factory/infra-controller/issues/84)
  and [IPv6-only sites](https://github.com/dsx-ai-factory/infra-controller/issues/6980)
  remain open. Firmware, DPU installation and fabric support need qualification
  beyond an IPv6-only tenant or admin overlay.
- Site Kea boot-stage DUID/IAID handoff work is in open
  [PR #9107](https://github.com/dsx-ai-factory/infra-controller/pull/9107).
  The opt-in no-MAC relay fallback is in open
  [PR #9866](https://github.com/dsx-ai-factory/infra-controller/pull/9866).
  Do not rely on either open PR as installed behavior. Follow the deployed
  [DHCPv6 client-identity requirements](../../provisioning/dhcpv6-deployment.md).
- [IPv6-only FNN underlay](https://github.com/dsx-ai-factory/infra-controller/issues/6981),
  [IPv6-only DPU-served DHCP qualification](https://github.com/dsx-ai-factory/infra-controller/issues/6982),
  and [Spectrum-X DPA](https://github.com/dsx-ai-factory/infra-controller/issues/5404)
  are separate open work. Preserve IPv4 infrastructure where required.
- Tenant RA does not include prefix delegation or RA DNS Search List (DNSSL).
  DHCPv6 domain search and RDNSS are distinct options. Do not enable IPv6 tenant
  RA on unsupported interface shapes or infer HBN support from valid YAML.
- IPv6 FMDS requires its own
  [transport setup](../../dpu-management/dpu-lifecycle-management.md#ipv6-metadata-transport).
  An IPv6 field in metadata does not prove metadata can be fetched over IPv6.

The 2.6-targeted [IPv6 NTP issue](https://github.com/dsx-ai-factory/infra-controller/issues/7179)
remains open, but its [implementation PR](https://github.com/dsx-ai-factory/infra-controller/pull/8352)
is merged. Core accepts both families in `siteConfig.ntp_servers`; upgraded DPU
agents use IPv6 entries for option 56. The site Kea6 workload instead uses
`dhcp.v6NtpServers`. Follow
[NTP configuration](../../provisioning/ip-and-network-configuration.md#configure-ntp-for-dhcp-clients)
for per-family fallback and rollout requirements. Preserve service-discovered
IPv6 NTP records until all agents support the configured list.

Before rollout, qualify the intended HBN/fabric, OS and firmware together:
RA flags and default route, DHCPv6 assignment and renewals, resolver membership
and reachability, AAAA/PTR answers for DNS-publishing addresses, bidirectional
traffic, reboot/reprovisioning,
and release cleanup. Capture the component revisions and observed results.
The broader [IPv6 DNS and documentation tracker](https://github.com/dsx-ai-factory/infra-controller/issues/2417)
is planning context; implementation and deployed behavior take precedence over
older epic descriptions.
