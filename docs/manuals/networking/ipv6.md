# IPv6 Customer Guide

Use this guide to configure and verify IPv6 on **NICo 2.6**. Start with a
dual-stack network so you can verify IPv6 connectivity while retaining IPv4
access. Choose the procedure that matches your network:

- For a routed [FNN](../../glossary.md#fnn) tenant network, follow the
  [dual-stack walkthrough](#dual-stack-walkthrough). The DPU supplies the IPv6
  default route through router advertisements (RAs).
- For a Flat VPC, configure routing and RAs on the physical network. For an FNN
  admin network, configure the host-facing overlay separately. Refer to
  [Flat and Admin Networks](#flat-and-admin-networks).

## Feature Matrix

The matrix applies to matching NICo 2.6 Core, REST, DPU agent, DHCP, and Helm
chart versions. IPv6-only FNN admin overlays and IPv6 metadata transport are
**Beta**. Keep IPv4 for the FNN underlay even if a host-facing interface uses
only IPv6.

| Network or service | NICo 2.6 behavior | Requirements and limits |
|---|---|---|
| FNN tenant, stateful | Dual-stack or IPv6-only host-facing interfaces; DHCPv6 address and RA default route | Routed interface: DPU owns first address of a `/127`; guest gets second address as a `/128` binding |
| FNN tenant, SLAAC | Per-VPC SLAAC; a `/64` per VPC-prefix-backed interface; options-only DHCPv6 | Select at VPC creation; immutable; NICo tenant RA requires routed `/64` interfaces |
| FNN admin | IPv4-only, dual-stack, or IPv6-only host-facing overlay; stateful DHCPv6 and separate admin RA | IPv6-only admin overlays are Beta; configure the FNN admin VPC and matching agents; admin SLAAC is disabled |
| Flat / zero-DPU | IPv6 allocation on physical `HostInband` segments, including dual-stack | Operator supplies fabric routing, RA/default route, reachability and isolation; site Kea serves DHCPv6 |
| Ethernet Virtualizer (ETV) | IPv6 excluded | Do not provision IPv6 ETV Subnets or carry incompatible IPv6 segments through a virtualization-type change |
| FNN underlay | IPv6 loopbacks, IPv6-unicast routes and host-route leaks | Retain IPv4 router IDs, loopbacks and VXLAN tunnel endpoints; fabric return routes are required |
| DNS | Inventory-derived AAAA and unambiguous PTR answers; IPv6 DNS transport when configured | Live forward domain and recorded address; VPC-prefix-generated tenant segments have no subdomain and publish no instance records |
| Resolver delivery | DHCPv6 option 23 on the DPU or site Kea6, plus RA Recursive DNS Server (RDNSS) options on routed FNN tenant interfaces | Tenant DHCP Option Sets can override option 23. RDNSS uses the DPU agent's list. |
| Core dependencies | IPv6 literals and DNS names for PostgreSQL, Vault and OpenTelemetry | Verify listener reachability, TLS and service operations |
| NTP | DHCPv6 option 56 on the DPU and site Kea6 | Configure separate [DPU and site NTP sources](#dns-and-time-services) |
| IPv6 boot | Site DHCPv6 boot URL and embedded iPXE IPv6 paths | Opt-in Kea deployment, relay identity and platform-specific firmware qualification |
| Metadata | IPv6 address data and opt-in IPv6 FMDS transport | IPv6 transport is Beta; configure listeners, networking and reply routes together |
| Entire site without IPv4 | Outside the scope of this guide | IPv6-only tenant or admin interfaces still require IPv4 for FNN underlay transport |
| Spectrum-X DPA / cluster interconnect | Outside the scope of this guide | Qualify IPv6 on this path separately |

Stretched L2 and SVI interfaces do not receive tenant RAs. For RA flags,
supported interface types, resolver refresh and withdrawal lifetimes, refer to
[Tenant IPv6 Addressing and Router Advertisements](../../dpu-management/dpu_configuration.md#tenant-ipv6-addressing-and-router-advertisements).

## Dual-Stack Walkthrough

This walkthrough creates a stateful FNN VPC and requests both address families
on one physical instance interface.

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

#### DNS and time services

Configure reachable IPv6 recursive resolvers. Follow
[DNS Configuration](../../provisioning/ip-and-network-configuration.md#3-dns-configuration)
to configure Unbound listeners and client access rules before exposing IPv6
Service VIPs. An IPv6 Service does not assign IPv6 networking to its pods.
Verify DNS over UDP and TCP from the managed network.

- **DPU-local DHCPv6.** The DPU agent supplies its IPv6 resolvers in option 23
  and in RDNSS on routed FNN tenant interfaces. For NTP option 56, set IPv6
  addresses in `siteConfig.ntp_servers`. If the list has no valid IPv6 entry,
  the agent uses the AAAA records for `carbide-ntp.forge`. IPv4 and IPv6
  fallbacks are independent.
- **Site Kea6.** Set `dhcp.v6DnsServers` for option 23 and
  `dhcp.v6NtpServers` for option 56 in the DHCP chart. Leaving
  `dhcp.v6NtpServers` empty omits option 56, even when
  `siteConfig.ntp_servers` contains IPv6 addresses.

When Core applies a tenant DHCP Option Set with IPv6 DNS servers to an instance
that boots from the set, those servers replace the default option 23 list.
On FNN, RDNSS still advertises the agent's IPv6 resolvers. Check both sources
in the guest because the guest decides which to use. During discovery-image
boot and reprovisioning, Core uses the NICo defaults. For details, refer to
[Resolvers Handed to Hosts](../../configuration/dns.md#resolvers-handed-to-hosts)
and [Configure NTP for DHCP Clients](../../provisioning/ip-and-network-configuration.md#configure-ntp-for-dhcp-clients).

#### DHCPv6 for physical networks

The DPU-local tenant DHCPv6 service receives preallocated bindings from Core.
You can complete this walkthrough without enabling site Kea6.

For physical out-of-band or Flat clients, follow
[Deploy DHCPv6](../../provisioning/dhcpv6-deployment.md) to prepare the stored
segments, configure relay routing and enable site Kea6. Assign a stable,
site-unique server identifier. Every client needs a valid DUID. NICo uses the
Ethernet MAC from relay option 79 when available, then falls back to the MAC
in an Ethernet DUID-LL or DUID-LLT. Without either MAC source, NICo drops the
request before Core discovery. DUID-EN and DUID-UUID clients, including
embedded iPXE with DUID-UUID, require a relay that supplies usable option 79.

### 2. Create a stateful FNN VPC and both prefix families

Use the tenant REST API and your normal authenticated request workflow. Paths
below are relative to `/v2/org/{org}/nico`; replace `{org}` and example IDs with
your organization and returned resource IDs. The examples show the networking
inputs. For authentication and request examples, refer to
[Getting Started with the REST API](../../../rest-api/openapi/getting-started.md).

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
only. Refer to [Reverse DNS](#reverse-dns) for forwarding and publication conditions.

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

Refer to [address allocation lifetime](../../provisioning/expected-machine-interfaces.md#address-allocation-lifetime)
for the supported paths for changing recorded addresses.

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
The optional `dhcpv6_link_address` selects a relay link by exact match. It does
not set an IPv6 gateway. The same reference describes the IPv6-only FNN admin
configuration. Non-FNN admin networks require an IPv4 prefix and gateway.

Editing the initial TOML and restarting Core does not change existing segments.
For an existing IPv4 BMC network on a **non-production** site, follow
[Add IPv6 to an Existing BMC Underlay](../../provisioning/dhcpv6-deployment.md#add-ipv6-to-an-existing-bmc-underlay).
The administrator can add a prefix only to a live, `Ready` underlay segment
with one IPv4 prefix and no VPC attachment. This procedure does not apply to
admin or tenant networks. Keep IPv4 management active. Adding the prefix alone
neither assigns a BMC address nor switches Redfish to IPv6.

## Reverse DNS

NICo publishes IPv6 PTR answers from recorded addresses with a single owner and
a live forward domain. For an overlay instance address, the PTR target is the
hostname derived from the IP address under the segment's DNS subdomain. For a
physical host or BMC, the target follows the host naming strategy. A
`host_inband` instance shares the host interface's ownership and does not
publish a second instance record.

A segment without a subdomain supplies no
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

## Deployment Checks and Limitations

- **Retain IPv4 infrastructure.** Verify DPU installation, IPv4 loopbacks and
  VXLAN tunnel endpoints, fabric return routes and service reachability before
  enabling an IPv6-only host interface.
- **Validate router advertisements on the target fabric.** Check the RA flags,
  default route, DNS servers and traffic in both directions with the deployed
  HBN version and guest OS. Tenant RAs do not provide prefix delegation or a
  DNS Search List (DNSSL). DHCPv6 domain search is separate from RDNSS.
- **Test boot and recovery.** Verify DHCPv6 address acquisition and renewal
  for stateful clients. If you boot over IPv6, check the
  [firmware-to-OS handoff](../../provisioning/dhcpv6-deployment.md#verify-the-boot-handoff)
  on each target platform. Repeat the connectivity and DNS checks after
  reboot and reprovisioning.
- **Enable metadata transport explicitly.** For IPv6 access to the NICo
  Metadata Service (FMDS), configure
  [IPv6 metadata transport](../../dpu-management/dpu-lifecycle-management.md#ipv6-metadata-transport)
  and verify a request over IPv6. A metadata response can contain IPv6
  addresses even when fetched over IPv4.
