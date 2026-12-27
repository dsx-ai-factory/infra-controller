# IP and Network Configuration

This guide is the single Day 0 reference for IP address management and in-band/out-of-band network configuration for a NICo deployment. It walks an operator through every IP pool that must exist, how DHCP and DNS are served, and how to verify each piece end-to-end. Follow this page once during initial site bring-up; subsequent host ingestion and tenant operations rely on the configuration described here.

The values here are entered into the `siteConfig` TOML block of `helm-prereqs/values/nico-core.yaml` (see [Quick Start Guide, Step 3c](../getting-started/quick-start.md#3c-configure-nico-core-site-deployment)) and into your site DNS and DHCP relay infrastructure. This page does not replace per-topic references — it consolidates them in the order an operator needs them. Sizing formulas, switch configuration, and BMC ingestion details are linked rather than duplicated.

---

## Prerequisites

Before configuring the items on this page, complete:

- [Hardware](../getting-started/prerequisites/hardware.md) — server, DPU, and BMC inventory.
- [Network Prerequisites](../getting-started/prerequisites/network.md) — VNI/ASN allocation, BGP/EVPN, route targets, and switch configuration.
- [BMC and Out-of-Band Setup](../getting-started/prerequisites/bmc-oob-setup.md) — physical BMC connectivity, DHCP relay, and credentials.

This page assumes the underlay and overlay routing decisions described in those pages have already been made.

### DHCP Cutover Checklist

Before connecting a rack for ingestion:

1. Agree a cutover window with the site owner. Have the owner stop the
   previous DHCP service from answering on the managed networks, including
   through old relay destinations, and verify that its replies have stopped
   before activating relay to NICo. Competing offers can give devices the
   wrong address, boot server, or DNS settings.
1. For networks using DHCPv4, activate IPv4 relay to the DHCPv4 VIP on UDP 67 (default LoadBalancer
   Service: `nico-dhcp-external`), as described in
   [BMC and Out-of-Band Setup](../getting-started/prerequisites/bmc-oob-setup.md).
   If DHCPv6 is enabled, use a separate IPv6 VIP on UDP 547 (default
   LoadBalancer Service: `nico-dhcp6-external`), following
   [Deploy DHCPv6](dhcpv6-deployment.md).
1. Verify the MAC-to-IP mapping for every Fixed allocation. A reservation for
   the host BMC does not reserve addresses for the DPU BMC or DPU OS. Account
   for each interface separately using
   [Expected Interface IP Allocation](#13-expected-interface-ip-allocation).
1. Exclude addresses still used by static devices or an external allocator
   from NICo's allocatable ranges. NICo's address-uniqueness checks cannot
   protect against another DHCP server or an unrecorded static assignment.
1. Check relay traffic, the resulting leases, and device MACs before ingesting
   the rest of the rack. If an IP has changed owners, follow the
   [Stale Exploration Record](../playbooks/stuck_objects/host_ingestion_failures.md#stale-exploration-record)
   checks before retrying discovery.

---

## 1. IP Pool Allocation

NICo consumes IP addresses from three distinct sources:

| Source | Owner | Used for |
|---|---|---|
| The parent datacenter | External infrastructure (not NICo) | Control-plane management network IPs (site controller node BMCs, K8s node IPs) |
| Operator-supplied subnets configured at install time | NICo `siteConfig` | Admin network, DPU loopbacks, VPC loopbacks, tenant networks |
| The OS install image | Site operator (static assignment) | Site controller host OS ↔ DPU PF representor `/31` |

Plan capacity for all pools **before** running `setup.sh`. Pools can be grown at runtime without a restart, but an exhausted pool blocks the next provisioning operation immediately. A 20–25% headroom margin over expected peak allocation is a reasonable default.

For per-pool sizing formulas (servers, DPUs, VPCs, instance types), see [Network Prerequisites — IP Address Pools](../getting-started/prerequisites/network.md#ip-address-pools).

### 1.1 Loopback Address Pools

NICo defines two named loopback pools using `[pools.<name>]` tables. Prefer the
file selected by `initial_objects_file`; legacy tables in `siteConfig` remain
accepted with deprecation warnings. See [Resource Pool Backends](../configuration/resource-pool-backends.md)
for configuration sources and Helm mounts.

| Pool name | Allocation unit | Required | Purpose |
|---|---|---|---|
| `lo-ip` | One IP per managed DPU | Yes | DPU loopback advertised over BGP; VTEP address for the VXLAN underlay; BGP peer identifier |
| `vpc-dpu-lo` | One IP per (VPC, DPU) pair | When `fnn.use_vpc_vrf_loopback` is enabled | Loopback in the VPC’s VRF for Admin, tenant, and active Service VPC interfaces. See [allocation and retention](../manuals/networking/ip_resource_pools.md#vpc-dpu-lo--vpc-dpu-loopback-ips) |

When defining new inventory, supply either a `prefix` or one or more `ranges`. An empty ranges list counts as absent. See [definition validation](../manuals/networking/ip_resource_pools.md#pool-definition-structure) for existing-pool behavior.

```toml
[pools.lo-ip]
type = "ipv4"
prefix = "10.180.62.0/26"

[pools.vpc-dpu-lo]
type = "ipv4"
ranges = [
  { start = "10.180.63.1", end = "10.180.63.254" },
]
```

For pool semantics, runtime inspection (`nico-admin-cli resource-pool list`), and the `grow` operation, see [IP Resource Pools](../manuals/networking/ip_resource_pools.md).

> **Note:** Tenant workload IPs (the addresses an instance sees on its NICs) are not managed through these pools.

### 1.2 Host OS IP Assignment

The host OS on each site controller node receives its primary IP from the parent datacenter (typically via DHCP). NICo does not assign or manage the site controller's host OS IP.

For each site controller node that participates in DPU mode, a single `/31` point-to-point subnet is allocated between the host OS and the DPU PF representor. These IPs are **statically assigned at OS install time** — not by NICo and not by the parent datacenter DHCP server. One `/31` per site controller node (with DPUs) is required; nodes without DPUs need only one host IP.

For managed hosts (ingested machines), the host OS IP comes from the **admin network** until the host is assigned to a tenant:

- The admin network is a NICo-managed pool. Allocations are made by `nico-api` and pushed to the host via DHCP.
- For IPv4, size the admin network for at least one usable IP per managed server, plus network and broadcast addresses. Multiple admin segments may be declared in `[networks.<name>]`; each managed host sources its admin IP from whichever segment matches.
- When a tenant is assigned, the host's interfaces leave the admin network and join the relevant tenant networks (see [Network Prerequisites — Tenant Networks](../getting-started/prerequisites/network.md#tenant-networks)).

The admin network is defined in the `[networks.admin]` block of `siteConfig`:

```toml
[networks.admin]
type = "admin"
prefix = "10.180.64.0/24"
gateway = "10.180.64.1"
mtu = 1500
reserve_first = 5
```

This IPv4 definition requires a gateway within its prefix. For other prefix
combinations and gateway omission rules, refer to
[Initial Network Configuration](#initial-network-configuration).

### 1.3 Expected Interface IP Allocation

Use an Expected Machine declaration to choose how NICo assigns addresses to a physical interface:

| Policy | Behavior |
|---|---|
| **Dynamic** | At DHCP discovery, NICo allocates an address from the segment selected by the DHCP relay or DHCPv6 link address. |
| **Fixed** | NICo reserves the configured `fixed_ip` as Static for its address family before serving DHCP. The address normally selects the managed segment whose prefix contains it; [legacy inferred reservations](expected-machine-interfaces.md#network-segment-selection) can fall back to `static-assignments`. |
| **Retained** | NICo selects an address through DHCP and immediately stores it as Static. It remains reserved until explicit removal or deletion of the machine-interface record. |
| **Preserved** | NICo learns the first stateful DHCP address for each family and stores it as Static. After interface deletion, NICo keeps the address for the same MAC instead of returning it to the pool. |

You can mix policies across interfaces on the same machine or site. The physical roles (`host`, `dpu_os`, `dpu_bmc`, and `host_bmc`) support all four policies. Preserved requires a matching physical MAC on an Admin, Underlay, or HostInband segment. It cannot apply to a DPU-backed host Admin link: that address follows the host when the primary DPU changes. A new declaration with no explicit policy uses Fixed if it has a `fixed_ip`. Otherwise, the Host BMC defaults to Retained and the other physical roles default to Dynamic.

The separate `dpu_loopback` role reserves a Fixed address from `lo-ip` or
`lo-ip-v6`, selected by the DPU OS/admin MAC. It does not participate in DHCP
or physical-interface allocation. See [deterministic DPU loopback reservations](../manuals/networking/ip_resource_pools.md#deterministic-dpu-loopback-reservations).

Each family uses the configuration in effect at its first successful DHCP or Static allocation. One Preserved declaration can cover both families. For a MAC other than the top-level BMC MAC, a separate Fixed declaration for one family takes precedence in that family. For example, with a Fixed IPv4 address and an addressless Preserved declaration, only IPv6 learns a Preserved address. A later policy edit does not change an existing allocation. See [IP Allocation Policies](expected-machine-interfaces.md#ip-allocation-policies) and [Preserve a DHCP Address](expected-machine-interfaces.md#preserve-a-dhcp-address).

#### Physical Management Networks

Every host BMC, DPU BMC, and DPU OOB interface needs an address on a physical management network. These policies require a NICo-managed segment except for two legacy Fixed cases. An inferred Fixed `host` declaration can use `static-assignments` outside managed prefixes. A Host BMC without a segment guard can also use that fallback with an inferred Fixed policy or a Fixed policy set only in the top-level compatibility fields.

The usual deployment places these interfaces on an `Underlay` segment. A host with no managed DPUs can instead place its BMC and host OS on [one shared HostInband subnet](#15-shared-hostinband-for-a-host-bmc-and-host-os). DPU BMC and DPU OOB interfaces remain on `Underlay` segments.

#### Host BMC Compatibility Fields

The top-level Expected Machine fields `bmc_ip_address` and
`bmc_ip_allocation` control host-BMC allocation.

For `nico-admin-cli em add` and `em patch`, `--bmc-ip-allocation` accepts `unspecified`, `auto`, `dynamic`, `fixed`, `retained`, or `preserved`. In a JSON file for `em update` or `em replace-all`, the top-level `bmc_ip_allocation` accepts `Unspecified`, `Auto`, `Dynamic`, `Fixed`, `Retained`, or `Preserved`, or their respective numbers from `0` through `5`. A nested `ip_allocation` uses lowercase `"preserved"`. Direct gRPC clients use the corresponding `BMC_IP_ALLOCATION_TYPE_*` values for the top-level field.

The table describes a new entry configured only through the top-level fields. An explicit `unspecified` flag or `"Unspecified"` file value resets the top-level policy to Auto, which infers the policy from the address.

| Expected Machine configuration | Effective policy | Behavior |
|---|---|---|
| Omit both fields, or select Auto without an address | **Retained** (default) | DHCP selects the family's first address and immediately stores it as Static. |
| Set `bmc_ip_address`; omit `bmc_ip_allocation` or select Auto | **Fixed** | NICo reserves and serves the configured address. |
| Select Dynamic without an address | **Dynamic** | DHCP allocates a normal lease that can expire and change. |
| Select Retained without an address | **Retained** | Same retained behavior as the default. |
| Select Preserved without an address | **Preserved** | NICo learns an address through DHCP and keeps it reserved for this BMC MAC after interface deletion. |
| Select Fixed with `bmc_ip_address` | **Fixed** | Same fixed behavior as inferred Auto. |

With top-level fields alone, Fixed requires `bmc_ip_address`. A nested `host_bmc.fixed_ip` can supply the same address. Dynamic, Retained, and Preserved reject a configured address. NICo rejects an unspecified (`0.0.0.0` or `::`), multicast, or IPv4 limited-broadcast (`255.255.255.255`) `bmc_ip_address`, including their IPv4-mapped IPv6 forms where applicable. NICo does not write a learned address back to `bmc_ip_address`.

`em update --filename` uses Core PATCH when available. A supplied top-level policy overrides a nested edit even when it is unchanged from an export. When editing the nested policy, update or omit `bmc_ip_allocation` as well. To select Preserved, omit both `bmc_ip_address` and `host_bmc.fixed_ip`. For differences between PATCH, legacy full updates, and `em replace-all`, see [Configure Host BMC Allocation](expected-machine-interfaces.md#configure-host-bmc-allocation).

#### Capacity and Network Setup

**Per node**, expect to allocate:

- 1 IP for the host BMC.
- For hosts with DPUs: 1 IP for the DPU ARM OS + 1 IP for the DPU BMC, per DPU.

In the conventional topology, a host with one DPU therefore consumes three OOB
addresses. When a host with no managed DPUs shares HostInband, its one BMC
address is capacity on that HostInband segment rather than on a dedicated OOB
segment.

The conventional OOB management network is declared as one or more
NICo-managed `Underlay` network segments in `siteConfig`
`[networks.<name>]` blocks. Each segment has its own prefixes, MTU, and
IPv4 gateway when applicable. The switches **must relay DHCP traffic** to
the VIP for the corresponding address family, as described in the
[DHCP Cutover Checklist](#dhcp-cutover-checklist). They must not assign
addresses themselves. Refer to
[BMC and Out-of-Band Setup](../getting-started/prerequisites/bmc-oob-setup.md)
for switch-side relay configuration.

### 1.4 Configure Host BMC IP Allocation

For sites that require a preassigned host BMC IP, add a `host_bmc` entry whose
MAC matches the top-level `bmc_mac_address`. Admin CLI manifests use protobuf
enum number `2` for the Underlay segment type:

```json
{
  "expected_machines": [
    {
      "bmc_mac_address": "C4:5A:B1:C8:38:0D",
      "bmc_username": "root",
      "bmc_password": "<bmc-password>",
      "chassis_serial_number": "SERIAL-1",
      "interfaces": [
        {
          "mac_address": "C4:5A:B1:C8:38:0D",
          "role": "host_bmc",
          "ip_allocation": "fixed",
          "fixed_ip": "10.180.70.11",
          "network_segment_type": 2
        }
      ]
    }
  ]
}
```

For this fixed declaration:

- NICo records the fixed intent with the Expected Machine. The reservation
  applies only before that family's first DHCP or Static allocation. Updating the
  template does not guarantee immediate allocation of a missing family.
- After NICo creates the reservation, DHCP DISCOVER from that BMC's MAC is
  answered with the reserved address; `nico-dhcp` does not draw another address
  for that host.
- For a BMC on a managed segment, the address must fall within that segment's
  prefix. It can be inside the segment's otherwise-dynamic pool: once the
  reservation exists, NICo's address-uniqueness constraint prevents the
  dynamic allocator from assigning it to another interface.
- The optional `underlay` segment guard rejects the configuration if the
  containing segment has another type.

Expected Machine edits do not replace an existing DHCP or Static allocation.
For the SLAAC exception, allocation lifetime, and targeted address changes,
refer to
[Address Allocation Lifetime](expected-machine-interfaces.md#address-allocation-lifetime).

The legacy top-level `bmc_ip_address` and `bmc_ip_allocation` fields remain
supported. Existing manifests that only set `bmc_ip_address` work without conversion.
For precedence when both forms are present, refer to
[Configure Host BMC Allocation](expected-machine-interfaces.md#configure-host-bmc-allocation).

For the full `expected_machines.json` schema and upload command, see
[Ingesting Hosts](ingesting-hosts.md).

### 1.5 Shared HostInband for a Host BMC and Host OS

NICo supports connecting a host's BMC and host OS NIC to the same physical
subnet/VLAN when the host has no managed DPUs. This applies when the effective
DPU policy is `ignore` (no managed DPU) or `nic` (an installed DPU operates as
a plain NIC). Each interface receives its own address from one `HostInband`
segment.

Model the prefix **once**, as `HostInband`. Do not also declare an `Underlay`
segment for the same prefix. NICo enforces globally non-overlapping network
prefixes, so duplicate, nested, or partially overlapping segment definitions
are rejected. Machine-interface addresses are also globally unique.

The shared topology has these requirements:

- Configure the `HostInband` segment with `allocation_strategy = "dynamic"`
  (the default) whenever either interface needs an unreserved DHCP allocation.
  To obtain a lease on a `reserved` segment, the interface needs a [reservation for the requested family](expected-machine-interfaces.md#allow-only-reserved-addresses).
- Associate the segment with a valid DNS subdomain. Network creation at
  startup requires one selected initial forward domain and associates the
  segment with it automatically; startup skips segment creation if no forward
  domain can be selected unambiguously. A segment created at runtime with
  `nico-admin-cli network-segment create` requires `--subdomain-id`.
- Size the prefix for distinct host-BMC and host-OS addresses and set
  `reserve_first` high enough to protect gateway or infrastructure addresses.
- Declare every data-NIC MAC for a host with no managed DPUs in that host's Expected Machine `interfaces` array. Mark one data NIC `primary: true`; it is the host's boot interface. NICo rejects declarations with more than one primary. In an admin CLI JSON manifest, set `"network_segment_type": 3` to require HostInband so DHCP rejects a relay candidate of another type. See the [zero-DPU site setup](../manuals/vpc/flat_vpcs_zero_dpu.md#site-operations-operator).
- Register the BMC MAC and credentials at the top level of the Expected Machine. For a new `host_bmc` entry with no top-level address or policy, omitting `ip_allocation` and `fixed_ip` selects Retained. To reuse the address after interface deletion, set `ip_allocation` to `"preserved"` to keep the DHCP-selected address, or to `"fixed"` with a `fixed_ip` in the HostInband prefix to supply your own.
- Configure the BMC-facing and host-NIC-facing switch ports so DHCP reaches
  `nico-dhcp` with relay/link metadata that identifies the HostInband prefix.

For IPv4, NICo selects candidate segments whose prefix contains the relay's
`giaddr`; `giaddr` does not need to equal the configured gateway. For DHCPv6,
an exact configured link-address match is authoritative, with prefix
containment used as a fallback. VLAN ID, circuit ID, remote ID, and physical
cabling do not themselves select a NICo segment, although the switch
configuration determines which relay/link address NICo receives.

This is a host-BMC exception only. Do not place a DPU BMC or DPU OOB interface
on HostInband; those endpoints retain the conventional `Underlay` model.

<Warning>
Sharing the host-facing L2 network removes the network-level OOB isolation that
a dedicated management VLAN provides. The BMC still operates independently of
the host OS, but it can be reachable from the same physical network unless the
fabric supplies ACL, VRF, private-VLAN, or equivalent isolation. Treat that as
an explicit site security decision.
</Warning>

---

## 2. DHCP Configuration

DHCPv6 for relay-facing physical networks is opt-in and uses a separate Kea6 workload and relay VIP. [Deploy DHCPv6](dhcpv6-deployment.md) describes network requirements, stable server identity, values, and deployment verification. IPv6-only FNN admin networks use the DPU-local DHCPv6 service described in [Initial Network Configuration](#initial-network-configuration).

### 2.1 How `nico-dhcp` Works

`nico-dhcp` is **not** a standalone DHCP daemon. It is a [Kea DHCP](https://www.isc.org/kea/) hooks library (`cdylib`) loaded into the upstream Kea v4 server inside the `nico-dhcp` container. Every DHCPDISCOVER/REQUEST is intercepted by the hooks library and forwarded to `nico-api` over mTLS gRPC (the `discover_dhcp` RPC). `nico-api` decides what address to lease based on:

- Whether the interface already has a DHCP or Static address for the requested
  family. NICo reuses it without applying later Expected Machine edits.
- For a family's first allocation, Fixed uses the configured address for that family. Dynamic, Retained, and Preserved use the segment selected by the relay. Preserved first checks for a compatible parked address for the requesting MAC and family; a mismatch leaves the address reserved. Ordinary DHCP without an explicit replacement policy and allocations on a Tenant network do not release a parked physical address.
- Removing a DHCP or Static address without deleting the interface does not reapply the inventory policy: subsequent pool allocation uses ordinary DHCP. An address learned under Preserved cannot be removed this way; deleting the interface parks it. See [Address Allocation Lifetime](expected-machine-interfaces.md#address-allocation-lifetime).
- Vendor class (option 60) determines whether the client is a PXE/iPXE/BlueField boot client, which influences the boot options returned.

This per-request `discover_dhcp` flow describes the site Kea service. The DPU-local DHCPv6 server that serves tenant hosts does not allocate through `discover_dhcp`. The agent receives the precomputed stateful binding or SLAAC prefix, interface fully qualified domain name (FQDN), DHCPv6 server preference, and any tenant DHCP Option Set values in `GetManagedHostNetworkConfig`. It combines them with startup-discovered DNS and NTP service addresses and fixed lifetimes (3,600-second preferred and 7,200-second valid, hardcoded in `crates/agent/src/dhcp.rs`) when configuring its local server. While Core includes a DHCP Option Set with IPv6 DNS servers in that response, those servers replace the startup-discovered list in option 23. Core omits the set in some instance states, including discovery-image boot and reprovisioning, even while the host uses tenant networking. Routed FNN tenant IPv6 addressing, router advertisement (RA) flags, DNS delivery, and exclusions are documented in [DPU Configuration](../dpu-management/dpu_configuration.md#tenant-ipv6-addressing-and-router-advertisements).

The hook callouts (`lease4_select` and `lease4_renew`) overwrite the lease that Kea would have selected — `yiaddr`, valid lifetime, and DHCP options are replaced with the values `nico-api` produced, and the hook can return `SKIP` to cancel Kea's own lease assignment and database write. The result is written to Kea's memfile (`kea-leases4.csv`), but the authoritative record lives in `nico-api`. From an operator perspective this means:

- The state-of-truth for every lease lives in `nico-api`'s database, not in Kea's lease file.
- There is no standalone DHCP reservation file. Use a Fixed Expected Machine
  declaration or [assign a Static address to an existing interface](expected-machine-interfaces.md#allow-only-reserved-addresses).
- If `nico-api` is unreachable, the hooks library serves cached negative responses (negative cache TTL: 5 minutes); this is a degraded-mode safety net, not a fallback pool.

### 2.2 DHCP Configuration for Physical Machine Interfaces

The relay-facing physical interfaces below use the site's DHCP service. For IPv4, `nico-api` selects candidate segments whose prefix contains the relay's `giaddr`, not by the configured `gateway`. DHCPv6 uses an exact configured link-address match when present and otherwise falls back to prefix containment. A DPU-backed host Admin link uses a separate allocation path; allocating an address there does not release a parked address for that MAC.

| Interface | DHCP request originates on | Served from |
|---|---|---|
| Host BMC | Usually the OOB management network; optionally a shared host network when the host has no managed DPUs | The relay-selected `Underlay`, or the supported shared `HostInband` segment |
| DPU BMC | OOB management network | The relay-selected `Underlay` segment |
| DPU OOB (ARM OS) | OOB management network | The relay-selected `Underlay` segment; it can share the DPU BMC segment or use another Underlay prefix |
| Host OS NIC without managed DPUs | Host-facing physical network | The relay-selected `HostInband` segment |

<a id="seed-network-configuration"></a>

#### Initial Network Configuration

Use `[networks.<name>]` blocks in `siteConfig` or the file specified by
`initial_objects_file` to define the network segments that `nico-api` creates
at startup. It creates missing segments and saves their initial definitions.
Editing these definitions and restarting `nico-api` does not update existing
segments. To add IPv6 without replacing an IPv4 BMC segment, refer to
[Add IPv6 to an Existing BMC Underlay](dhcpv6-deployment.md#add-ipv6-to-an-existing-bmc-underlay).

A network prefix identifies a range of IP addresses using CIDR notation, such
as `192.0.2.0/24` for IPv4 or `2001:db8:1::/64` for IPv6. An IPv4-only segment
has one IPv4 prefix; an IPv6-only segment has one IPv6 prefix. A dual-stack
segment has one prefix of each address family.

[FNN](../glossary.md#fnn) admin networks support IPv4-only, dual-stack, and
IPv6-only prefixes. Without FNN, an `admin` segment requires an IPv4 prefix and
gateway. Before configuring IPv6-only admin networking, deploy Core and
DPU-agent builds containing [PR #7651](https://github.com/dsx-ai-factory/infra-controller/pull/7651),
tracked in [IPv6-only FNN admin networking](https://github.com/dsx-ai-factory/infra-controller/issues/7178).

IPv6-only admin networking changes the host-facing overlay. Retain IPv4 DPU
loopback addresses and IPv4 VXLAN tunnel endpoints. This transport requirement
does not restrict the address families of physical `underlay` segments.

The following example defines a new admin segment on an existing FNN-configured
site. Update the existing `[fnn.admin_vpc]` table in `siteConfig` and add the new
network definition; do not duplicate existing TOML tables. Retain the physical
networks, resource pools, site routing configuration, and any existing
`[fnn.admin_vpc.routing_profile]`. Keep the admin VNI and route-target settings
aligned with your fabric configuration.

Replace the prefix and admin VPC VNI with your site allocations. Keep the fixed
admin VNI outside the `vpc-vni` and `external-vpc-vni` allocation pools,
including later pool growth. Apply the following settings:

```toml
[fnn.admin_vpc]
enabled = true
vpc_vni = 10000

[networks.admin]
type = "admin"
prefix = "2001:db8:9::/64"
mtu = 1500
reserve_first = 3
```

When `[fnn.admin_vpc]` is present, `enabled` is required. Set it to `true` to
select FNN for admin networking. Omitting the table or setting `enabled = false`
leaves admin FNN disabled. When enabled, `vpc_vni` is required. Startup fails if
it is omitted or another VPC already uses the value. NICo attaches all admin
segments, including existing ones, to the admin VPC. Startup attempts to
allocate missing switch virtual interface (SVI) addresses.

With `reserve_first` set to `3` or more, FNN uses the third address in the prefix for the SVI. In the IPv6 example, that is `2001:db8:9::2`, independent of the `gateway` setting. If the designated physical address is attached to an interface or parked for a MAC, NICo reports a conflict instead of choosing another address. With fewer than three reserved addresses, NICo selects from the pool and skips those addresses. A tenant VPC can use the same numeric IP without blocking the physical SVI. See [Resolve an SVI Address Conflict](#resolve-an-svi-address-conflict).

On each enabled startup, NICo reconciles `vpc_vni` with the existing admin VPC.
Changing it updates that VPC's requested and active VNI; coordinate the change
with your fabric configuration. This differs from the seed-only behavior of
`[networks.*]` definitions: existing segment prefixes are not migrated.

This IPv6-only example omits `gateway`, `prefix_v6`, and `dhcpv6_link_address`.
Host admin address allocation during discovery does not require relay metadata.
Use a DPU-backed primary admin interface for this path. The DPU attached to that
interface serves stateful DHCPv6 and router advertisements (RA); other DPUs do
not serve admin DHCPv6 or RA. Use a DHCPv6 client for the admin address; SLAAC is
disabled on this path. The IPv6 host route is `/128`; RA advertises the containing
segment prefix with managed address configuration enabled and autonomous
address configuration disabled.

This DPU-local service does not require enabling the central Kea6 workload.
This configuration does not qualify IPv6 boot support in host firmware or iPXE.

##### Resolve an SVI Address Conflict

Use the conflicting IP and prefix from the `nico-api` error. For a configured FNN Admin segment, the next step depends on the [backends for the `vlan-id` and `vni` pools](../configuration/resource-pool-backends.md#support-boundary):

- **Both pools are Integrated:** Startup saves the networks first. A conflict logs `Failed to update SVI IP` and startup continues. Existing SVIs remain in place, but none of the affected segment's missing SVIs are assigned.
- **Either pool uses a provider (`grpc` or `postgres`):** A conflict while creating or repairing a configured FNN Admin segment stops that `nico-api` replica before it opens its API listener. A new segment is not saved; an existing segment keeps its prior state.

Use a serving, authenticated admin API endpoint for the same site database. If none is available, give the IP, prefix, and startup error to the site administrator to restore API access before attempting these steps.

1. Run [machine-interfaces show-reserved-addresses](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/machine-interfaces/machine-interfaces-show-reserved-addresses.md) with `--address` set to the conflicting IP. A row identifies the MAC for which NICo parked the address. If no row appears, run `nico-admin-cli ip find <ip>` and look for the matching machine interface ID. A tenant instance or containing prefix alone is not the physical owner. If you cannot identify the owner, stop and have the site administrator investigate.
1. **If the device must keep the address, keep its allocation.** For a new segment that was never saved, choose a nonconflicting prefix in its `[networks.*]` definition before retrying. For a stored prefix, editing that definition does not move the SVI. Have the network owner plan a replacement for the conflicting segment; leave the address in place in the meantime.
1. **If the SVI should get the address, coordinate with the device owner.** For an attached interface, follow [Address Allocation Lifetime](expected-machine-interfaces.md#address-allocation-lifetime) to reassign an ordinary address. The `static` address type alone does not establish preservation. If NICo reports that the address is preserved for a MAC, wait for planned interface deletion, then repeat the parked-address lookup. To release a confirmed parked address, use [machine-interfaces release-reserved-address](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/machine-interfaces/machine-interfaces-release-reserved-address.md) with both the conflicting `--address` and the listed `--mac-address`. Verify that it reports only the intended IP. Release never changes an attached address.
1. After resolving the conflict, restart `nico-api` to retry startup assignment, or retry the segment or VPC operation that reported the conflict. Releasing an address alone does not assign the SVI. Run `nico-admin-cli network-segment show` to find the segment ID, then `nico-admin-cli network-segment show <segment-id>`. Confirm the expected `SVI IP` for each affected `Prefix`. The separate `Gateway` field and a ready API replica do not prove assignment.

##### Network Prefix and Relay Configuration

The prefix and relay fields have the following contract:

| Field | Purpose |
|---|---|
| `type` | Type of segment to create: `admin`, `underlay`, or `hostinband`. Tenant segments are created through the API, not through these configuration blocks. Expected Interfaces can use the corresponding guard described in [Network Segment Selection](expected-machine-interfaces.md#network-segment-selection). |
| `prefix` | Required IPv4 or IPv6 CIDR. Use an IPv4 CIDR for IPv4-only or dual-stack definitions, or an IPv6 CIDR for IPv6-only definitions. |
| `prefix_v6` | Optional IPv6 CIDR. Omit it for IPv4-only or IPv6-only definitions. Set it only alongside an IPv4 `prefix` to create a dual-stack segment. It cannot replace `prefix` or accompany an IPv6 `prefix`. |
| `gateway` | Required when `prefix` is IPv4, including dual-stack definitions. Supply an IPv4 address within that prefix; it does not have to equal the relay's `giaddr`. IPv6-only definitions can omit it. This field does not configure an IPv6 gateway. |
| `dhcpv6_link_address` | Optional IPv6 address, without a CIDR suffix, used to match a DHCPv6 relay's link-address. Requires an IPv6 prefix. It can lie outside that prefix but must be unique across network prefixes. Omission leaves no explicit link-address match; it does not infer a gateway or relay address. |
| `mtu` | MTU advertised to clients on this segment, in bytes. Accepted range: 576–9000, inclusive. |
| `reserve_first` | Number of leading addresses in the prefix to hold back from the dynamic pool. A typical value is 5. |
| `allocation_strategy` | `dynamic` (default) permits pool allocation and Fixed reservations; `reserved` serves leases only for [reserved addresses](expected-machine-interfaces.md#allow-only-reserved-addresses) and does not allocate from a pool. |

Supply `type`, `mtu`, and `reserve_first` in every definition. Optional address
fields must be omitted rather than set to an empty string.

For dual-stack or IPv6-only segments, configure an MTU of at least 1280 bytes,
as required by [RFC 8200](https://www.rfc-editor.org/rfc/rfc8200.html#section-5).
NICo's configuration validation does not enforce this IPv6-specific minimum.

The following examples show the three prefix combinations. Replace the names
and addresses with your site values:

```toml
[networks.oob-v4]
type = "underlay"
prefix = "192.0.2.0/24"
gateway = "192.0.2.1"
mtu = 1500
reserve_first = 5

[networks.oob-dual-stack]
type = "underlay"
prefix = "198.51.100.0/24"
prefix_v6 = "2001:db8:1::/64"
gateway = "198.51.100.1"
dhcpv6_link_address = "2001:db8:ffff::1"
mtu = 1500
reserve_first = 5

[networks.oob-v6]
type = "underlay"
prefix = "2001:db8:2::/64"
mtu = 1500
reserve_first = 5
```

In the dual-stack example, `gateway` belongs only to the IPv4 prefix.
`dhcpv6_link_address` selects the segment by exact match even though the
relay address is outside its IPv6 prefix. The IPv6-only example omits both fields;
DHCPv6 segment selection can use prefix containment when no exact configured
link-address match exists.

Gateway omission for IPv6-only definitions requires a binary containing
[IPv6-only gateway support](https://github.com/NVIDIA/infra-controller/pull/5952),
tracked in [IPv6-only networks without a dummy gateway](https://github.com/NVIDIA/infra-controller/issues/5401).
Existing IPv6-only definitions can keep a supplied gateway of either address
family. NICo accepts that value for compatibility and retains it in the stored
initial definition, but does not attach it to the IPv6 network prefix.

If NICo created an IPv6-only network from a definition with a gateway, removing
that gateway from the configuration and restarting `nico-api` produces a
configuration drift warning. It does not rewrite the segment or its stored
initial definition. Before creating an IPv6-only network without a gateway,
check your rollback requirements: binaries predating this support cannot read
stored initial definitions without a gateway.

A conventional DPU site declares an `admin` segment and one or more `underlay`
segments covering its OOB relay scopes. A site with hosts that have no managed
DPUs also declares the required `hostinband` segments. The host BMC can use one
of those HostInband segments as described in
[section 1.5](#15-shared-hostinband-for-a-host-bmc-and-host-os).

To configure these flows:

1. **Declare the physical network segments in `siteConfig`.** Use the schema
   above. Each relay/link address must fall within the intended segment prefix,
   except a separately configured DHCPv6 link-address can select its segment by
   exact match.
1. **Configure the DHCP relay for each address family in use.** Send DHCPv4
   traffic to the `nico-dhcp-external` LoadBalancer VIP assigned in
   [Quick Start Step 3h](../getting-started/quick-start.md#3h-assign-service-vips).
   For optional DHCPv6, use the separate `nico-dhcp6-external` IPv6 VIP as
   described in the [DHCP Cutover Checklist](#dhcp-cutover-checklist).
   The relay-facing interface must cover the L2 broadcast domain whose clients
   it serves. In the shared HostInband topology, both the host BMC and host OS
   paths must produce relay metadata for that HostInband prefix.
1. **For Fixed policies**, upload `expected_machines.json` with the applicable
   interface reservations before the device first powers on. If the family
   already has a DHCP or Static allocation, changing the template does not
   replace it. Follow the targeted address update procedure in
   [Address Allocation Lifetime](expected-machine-interfaces.md#address-allocation-lifetime).
1. **For reservation-only segments**, set `allocation_strategy = "reserved"` and [reserve each required family](expected-machine-interfaces.md#allow-only-reserved-addresses) before the interface requests a lease. If the MAC still selects Preserved, a compatible parked address satisfies this requirement for its family. No policy can draw a new address from this segment's pool.
1. **Set `dhcp_servers`** in `siteConfig` to the list of DHCP server IPs
   reachable from bare-metal hosts. This list is informational and is passed
   through to agents; it does not change how `nico-dhcp` itself serves leases.
   May be left as `[]`.
1. **Set `ntp_servers`** in `siteConfig` to your NTP server IP addresses (IPv4 or IPv6). NICo uses this list to configure BMC NTP through Redfish during pre-ingestion, includes IPv4 entries in `DiscoverDhcp` responses, and passes both families to DPU agents for DHCP NTP options. NICo sends the list to BMCs in configured order, and some BMCs keep only the first entries (two on HPE iLO and AMI, three on Dell), so list the preferred servers first. Whether a BMC accepts an IPv6 NTP server depends on its firmware.

The values that `nico-dhcp` returns in DHCP options (nameservers, NTP servers, next-server, boot file, etc.) are sourced from:

- For the NTP sources, refer to [Configure NTP for DHCP Clients](#configure-ntp-for-dhcp-clients).
- Set `nico-dhcp.config.kea.hookParameters.nameservers` to the IPv4 VIP of the `unbound.nico` recursive resolver or the IPv4 address of another recursive resolver that can resolve site and service names. Refer to [DNS Configuration](#3-dns-configuration).
- The per-segment definitions in `siteConfig` `[networks.<name>]` blocks — gateway, MTU, additional routes.

The DPU-local DHCP server evaluates NTP precedence independently for each address family. Valid site-configured addresses replace service-discovered addresses only for the same family. When a family has no valid site-configured address, its service-discovered fallback is retained. Site-configured IPv4 addresses override DHCPv4 option 42, and site-configured IPv6 addresses override DHCPv6 option 56 on the DPU-local DHCP server without suppressing unconfigured fallbacks. DPU agents without IPv6 `ntp_servers` support ignore IPv6 entries and keep using the `carbide-ntp.forge` AAAA records for option 56, so keep those records until every DPU agent is updated.

#### Configure NTP for DHCP Clients

<Note>
You can use your own NTP servers or deploy the bundled `nico-ntp` service. The chart runs three chrony replicas by default. Set `nico-ntp.replicas` to change the replica count.

The chart defaults `nico-ntp.externalService.enabled` to `false`. The supplied [Quick Start values](../getting-started/quick-start.md#3g-configure-metallb) enable external Services. With the default Service type, enabling them creates one LoadBalancer Service per replica. Advertise only assigned addresses that clients can reach on UDP port 123. Refer to the [Helm values table](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#valuesnico-coreyaml) for the NTP and DHCP settings.

Configure NTP for the DHCP server that answers each client.

- **Relay-facing Kea DHCPv4.** Kea uses the IPv4 NTP addresses in `siteConfig.ntp_servers` for option 42.
  If the site list has no IPv4 address, set `nico-dhcp.config.kea.hookParameters.ntpServer` to one or more
  reachable IPv4 NTP addresses, separated by commas. The chart writes the fallback to both
  `nico-ntpserver` and `carbide-ntpserver`. The Kea hook reads `carbide-ntpserver`.
- **Relay-facing Kea DHCPv6.** When `nico-dhcp.dhcp.v6Enabled` is `true`, set `nico-dhcp.dhcp.v6NtpServers` to a comma-separated list of reachable IPv6 NTP addresses to advertise in option 56. Leave the value empty to omit option 56. Refer to [Deploy DHCPv6](dhcpv6-deployment.md).
- **DPU-local DHCP.** The DPU agent resolves `carbide-ntp.forge` at startup. If your deployed agent has custom source changes, confirm the exact hostname it queries. Provide A records for the IPv4 fallback and AAAA records for the IPv6 fallback, pointing to reachable NTP addresses. The DPU-local DHCP server advertises these fallback addresses to managed hosts in options 42 and 56, respectively, for each family that has no valid entry in `siteConfig.ntp_servers`. Refer to [NICo DNS Service Endpoints](#33-nico-dns-service-endpoints).

Set `siteConfig.ntp_servers` to the reachable IPv4 or IPv6 NTP addresses you want to use. During pre-ingestion, NICo attempts to set those servers on host BMCs through Redfish. After three failed attempts, NICo logs a warning and runs the initial pre-ingestion checks.
</Note>

### 2.3 How to Verify DHCP Is Working

After deployment, validate the DHCP path end-to-end:

**Confirm DHCPv4 LoadBalancer VIP assignment:**

```bash
kubectl get svc nico-dhcp-external -n nico-system
```

The Service type must be `LoadBalancer`, with an assigned IPv4 `EXTERNAL-IP`.
A `<pending>` IP indicates a MetalLB issue; refer to
[Reference Installation](../getting-started/installation-options/reference-install.md)
for troubleshooting. Address assignment alone does not prove that relay traffic
works. For optional DHCPv6, follow
[Deployment Verification](dhcpv6-deployment.md#deployment-verification-and-metrics)
for the separate IPv6 service and relay path.

**Tail `nico-dhcp` logs while a BMC powers on:**

```bash
kubectl logs -n nico-system -l app.kubernetes.io/name=nico-dhcp --tail=20 -f
```

Each DISCOVER should produce a log line showing the source MAC, the resolved segment, and either a leased address or a `discover_dhcp` gRPC error from `nico-api`. A `DeadlineExceeded` or `Unavailable` error means the hook cannot reach `nico-api`; check the `nico-api` LoadBalancer and TLS material.

**Inspect Kea's lease file** to confirm a lease was committed:

```bash
kubectl exec -n nico-system deploy/nico-dhcp -- \
    cat /var/lib/kea/kea-leases4.csv | head
```

The lease IP and MAC should match what `nico-api` allocated. The lease file is authoritative for Kea only — `nico-api` is the system of record.

**On the switch relaying the tested BMC or HostInband client**, verify packets
are being forwarded by checking its relay statistics (`show ip dhcp relay
statistics` on Cumulus / SONiC). DISCOVER packets sent should match OFFER
packets received.

For DHCP-related stuck states during ingestion, see the [WaitingForNetworkConfig playbook](../playbooks/stuck_objects/waiting_for_network_config.md).

---

## 3. DNS Configuration

NICo's DNS layer has two distinct pieces:

| Piece | Backed by | Serves |
|---|---|---|
| `nico-dns` | A standalone DNS server (the `carbide-dns` binary) that answers every query from `nico-api` record data (see [section 3.1](#31-nico-dns-zones-and-what-they-serve)) | The site's authoritative zones — generated from machine, instance, and tenant records in the `nico-api` database |
| `unbound` (recursive resolver) | Unbound | The resolver that managed machines (host BMCs, host OS, DPU OS, DPU BMCs) use for *all* DNS lookups |

These two roles are independent. Managed machines never query `nico-dns` directly — they query the recursive resolver, which forwards or recurses as needed.

### 3.1 `nico-dns` Zones and What They Serve

`nico-dns` serves the site's authoritative zones from `nico-api`'s database. It is a standalone DNS server: the binary listens on UDP and TCP 53 (`--listen`, default `[::]:53`) and answers each query by calling `nico-api` over gRPC for record data. It serves A, AAAA, and PTR records only, and it does not recurse; clients reach it through the recursive resolver ([section 3.2](#32-unbound-recursive-resolver-for-managed-machines)), not directly.

The zones served are seeded by the `initial_domain_name` field in `siteConfig` (for example, `mysite.example.com`). On first start, `nico-api` creates the corresponding domain record; `nico-dns` then exposes whatever records exist in that zone in `nico-api`'s database.

UFM endpoints under `default.ufm.<initial_domain_name>` are one example of records served this way when InfiniBand is configured (see [InfiniBand Setup](../playbooks/ib_runbook.md)).

Operators do not edit `nico-dns` zone files directly. Zone content is a function of `nico-api`'s database state.

For the record catalog these zones serve - machine, BMC, and instance names, plus the automatically derived reverse zones and their lifecycle - refer to [DNS](../configuration/dns.md).

To configure `nico-dns`:

1. Set `initial_domain_name` in `siteConfig` to your site's DNS domain.
1. Deploy the `nico-dns` StatefulSet; the binary listens on UDP/TCP 53 by default (`--listen=[::]:53`).
1. Assign a stable LoadBalancer VIP to the `nico-dns` service that listens on UDP/TCP 53 (one per replica via `perPodAnnotations`; see [Quick Start Step 3h](../getting-started/quick-start.md#3h-assign-service-vips)).
1. Delegate the `initial_domain_name` zone from your upstream DNS to those VIPs, or configure your recursive resolver to forward queries for the zone to them.

### 3.2 `unbound` Recursive Resolver for Managed Machines

Managed machines (host OS, DPU OS, host BMCs, DPU BMCs) need a recursive resolver that can resolve **both** the site-internal NICo service zone and external names. NICo deploys an `unbound` instance for this purpose.

The resolver address is distributed to managed machines via **DHCP option 6**, set in the `nico-dhcp` Kea hook parameter `carbide-nameservers` (the `config.kea.hookParameters.nameservers` Helm value emits it). Managed machines have no compiled-in resolver address — changing the resolver is a DHCP configuration change, not a rebuild.

The resolver is responsible for:

- Recursive resolution of external (public-internet) names — needed for package fetches, NTP, etc.
- Authoritative resolution of the NICo service zone (`.forge`, `.nico`, or whichever convention your deployment uses; see below).
- Forwarding to `nico-dns` for the site domain configured in `initial_domain_name`.

To configure `unbound`:

1. Populate the `local_data.conf` ConfigMap consumed by the `unbound` Helm chart with an A record for each IPv4 service VIP. To advertise the DPU-local NTP fallback through DHCPv6 option 56, also add AAAA records for reachable IPv6 NTP endpoints, as described in [NICo DNS Service Endpoints](#33-nico-dns-service-endpoints). The chart derives the record type from each address in `unbound.localData`.
1. Add a forward zone entry for `initial_domain_name` pointing at the `nico-dns` VIPs.
1. Allow public-internet recursion (the default for the upstream `unbound` image) unless your site is fully air-gapped.

The Unbound Deployment declares a ConfigMap Reloader annotation. Where that controller is installed, configuration changes trigger a rollout. Otherwise, restart the Deployment through the site's normal workflow. [Unbound IPv6 Transport](../configuration/dns.md#unbound-ipv6-transport) describes optional IPv6 DNS and metrics exposure, including the supplied-image contract and listener restart requirements. For external resolver VIPs, refer to [Unbound External Services](../configuration/dns.md#unbound-external-services).

### 3.3 `.nico` DNS Service Endpoints

A fixed set of NICo service hostnames are resolved by DPU agents, host PXE loaders, and other in-band management components at runtime. Some consumers use compiled hostnames and require DNS to redirect them. Scout's loader and update checker also accept boot URL overrides, as described below.

Two TLD conventions exist:

- **`.forge`** is the compiled default in `crates/agent/src/util.rs` and the host PXE loader scripts. The agent resolves `carbide-pxe.forge`, `carbide-ntp.forge`, etc. at startup. This is the TLD used by deployments built from the current binaries.
- **`.nico`** is the rebranded TLD documented in [DNS Service Endpoints](../configuration/dns-service-endpoints.md). Consumers with fixed compiled names need rebuilt images to use it. Scout can instead receive explicit boot URL overrides.

Choose the convention that matches your binaries. The stock names change both the first label and the TLD. For example, the NTP name is exactly `carbide-ntp.forge`, not `nico-ntp.forge`. Verify the name by checking what the agent actually resolves at startup with `kubectl exec -n nico-system <agent-pod> -- getent hosts carbide-ntp.forge`.

Use the following records for the hostnames queried by your deployed components:

| Hostname | Port | Resolves to | Purpose | Configurable at runtime? |
|---|---|---|---|---|
| `carbide-api.forge` (default) or `nico-api.nico` (rebranded image) | 443 | `nico-api` external LoadBalancer VIP | NICo gRPC API | Partly - there is no `NICO_API_URL` setting. Stock DPU agents use `carbide-api.forge` unless the interface is on the static-assignments segment and `external_api_url` is set; see [DNS Service Endpoints](../configuration/dns-service-endpoints.md) |
| `carbide-pxe.forge` (stock) or `nico-pxe.nico` (rebranded image) | 80 | `nico-pxe` LoadBalancer VIP | iPXE scripts, cloud-init, internal APT, and the legacy bootstrap-CA endpoint | The DNS record remains fixed for general consumers. Stock DPU agents still start if the lookup fails. See [DNS Service Endpoints](../configuration/dns-service-endpoints.md) for DHCP address requirements and retry behavior. DPF can separately configure bootstrap CA acquisition through a complete URL override or mounted Secret or ConfigMap. Non-DPF boot instructions include `pxe_uri`. Other consumers retain the compatibility hostname. |
| `carbide-static-pxe.forge` (stock fallback) | 80 | `nico-pxe` VIP in the reference Helm deployment, or a site-specific asset server | Full Scout filesystem and update checks | **Yes, at boot.** Refer to [Scout Static Boot Asset Server](../configuration/dns-service-endpoints.md#nico-static-pxenico---static-boot-asset-server) for full-image and update URL selection. |
| `carbide-ntp.forge` | 123 | Reachable `nico-ntp` VIPs or site NTP servers (A for IPv4, AAAA for IPv6) | Per-family NTP fallback for DPU-local DHCP when that family has no valid `siteConfig.ntp_servers` entry | Configure DNS records for the hostname compiled into the agent. When `siteConfig.ntp_servers` has no IPv6 address, an AAAA record enables DPU-local DHCPv6 to advertise NTP in option 56. Refer to [NTP Service](../configuration/dns-service-endpoints.md#carbide-ntpforge--nico-ntpnico---ntp-service). |
| `unbound.nico` | 53 | `unbound` LoadBalancer VIP | Recursive DNS resolver | Yes — the resolver address itself is distributed via DHCP option 6 |
| `otel-receiver.forge` (default) | 443 | OTel receiver VIP on the site controller | OTLP ingestion endpoint for DPU otel-collector sidecars | Yes — set in the otel-collector configuration YAML and re-deployed |

The static-asset row describes Scout's stock fallback. Boot URL overrides
select their own host, scheme, port, and destination.

One additional hostname, `socks.forge` (stock) or `socks.nico` (rebranded image), is hardcoded into the DPU agent as the SOCKS5 proxy that containerd uses to pull extension service images. Add a corresponding A record only if your environment runs a SOCKS5 proxy for that purpose; it is not part of every NICo deployment. For per-endpoint detail (consumers, in-cluster addresses, hardcode locations, and the `unbound`-vs-other-resolver guidance), see [DNS Service Endpoints](../configuration/dns-service-endpoints.md). That file is the canonical endpoint reference; the table above is the operator-facing summary.

> **Note:** The `.nico` service zone is private and is not a publicly
> registered TLD. It can be served on the conventional isolated OOB network or
> on a supported shared HostInband network. Configure the recursive resolver to
> treat it as locally authoritative and **not** forward it to upstream public
> resolvers.

#### Bootstrap CA Selection and Network Trust

If you do not configure a bootstrap certificate authority (CA), DPUs retain the
historical behavior and download
`http://<nico-pxe>/api/v0/tls/root_ca`. You can make the bytes served by that
legacy endpoint independent of PXE's own outbound API trust. Reference an
existing ConfigMap or Secret in the `nico-pxe` Helm release namespace:

```yaml
nico-pxe:
  bootstrapRootCa:
    configMapName: forge-root-ca # Set secretName instead for a Secret.
    key: ca.crt
```

Set either `configMapName` or `secretName`, but not both. If you set neither,
the chart preserves the old PXE deployment and payload path. This option can
serve a stable root instead of a rotating site intermediate. It does not
authenticate a CA fetched over DHCP-directed, DNS-resolved HTTP. Existing DPUs
retain the CA they already installed. A payload change affects only later
downloads unless you reprovision or refresh the DPU through another trusted
mechanism.

Outside Helm, set `FORGE_BOOTSTRAP_ROOT_CAFILE_PATH` to the PEM bundle path in
the `nico-pxe` container. If you do not set it, `nico-pxe` serves the file named
by `FORGE_ROOT_CAFILE_PATH`, preserving the historical bundle.

Non-DPF deployments can set `[dpu_config].bootstrap_ca_source` to `embedded`
or `mounted`. That setting applies only to DPU provisioning, not host Scout
boots. Embedded mode requires a site-specific BFB build with an explicit
`BOOTSTRAP_CA_PATH`. There is no default fallback for the dedicated embedded
payload. Existing legacy artifact inputs remain unchanged. Mounted mode
consumes the operator-populated final `/opt/forge/forge_root.pem` path instead
of the distinct embedded `/opt/forge/embedded_forge_root.pem` source. DPF
deployments use
`[dpf.dpu_agent_bootstrap_ca]` and support the legacy download or a mounted
Secret or ConfigMap. In legacy mode, `url` can replace the complete default
endpoint with an HTTP or HTTPS URL. The
[DPU Agent Bootstrap CA](../manuals/dpf.md#dpu-agent-bootstrap-ca) section
provides full URL and mounted-object examples. The shared published DPU agent
image does not embed a site CA. Non-network modes require a valid local bundle
and fail closed without falling back to the download. Upgrade code, images, and
boot artifacts before enabling them. Reprovision non-DPF DPUs. For DPF changes,
restart `carbide-api` and roll the DPU agent pods.

Before pinning a root, inspect the NICo API certificate chain with the same DNS
name the DPU uses:

```bash
export NICO_API_HOST='<nico-api-hostname-used-by-dpu>'
openssl s_client -connect "${NICO_API_HOST}:443" \
  -servername "${NICO_API_HOST}" -verify_hostname "${NICO_API_HOST}" \
  -showcerts -verify_return_error \
  -CAfile /path/to/site-bootstrap-roots.pem </dev/null
```

Confirm the server sends the issuing intermediate certificate as well as the
leaf. The bundle validates the server certificate independently of whether
client-certificate authentication is enabled. If each replacement intermediate
chains to the pinned root and the server presents the complete chain, clients
can validate leaf certificates across those rotations without replacing the
bundle. If an intermediate chains to a different root, stage and verify an
updated root bundle before rotating the server chain. TLS server authentication
does not authenticate the broader DHCP, DNS, iPXE, and user-data boot chain.
Embedded deployments must separately protect artifact integrity and enforce
Secure Boot or an equivalent trusted boot chain.

### 3.4 How to Verify DNS Is Working

**From the site controller**, confirm `nico-dns` is responding:

```bash
kubectl get svc nico-dns -n nico-system
dig +short @<nico-dns-vip> <initial_domain_name>
```

**From a managed physical-network vantage point** (a host BMC console, a
managed host's BMC web UI shell, or another client on its network), confirm the
service zone resolves.

The loop below assumes stock agents and that your deployment publishes the
listed records. For an image rebuilt with the rebranded names, replace the
complete `carbide-api.forge` and `carbide-pxe.forge` hostnames with
`nico-api.nico` and `nico-pxe.nico` in the loop and the reachability checks.
If `external_api_url` is set, also check its hostname from the
static-assignments segment.
The loop checks `carbide-static-pxe.forge`, Scout's stock fallback. If
Scout's effective full-image or update URL names a different host, add that
hostname. Also check the hostname in Scout's `pxe_uri=` bootstrap-CA URL.
When that argument is absent or empty, the CA hostname is `carbide-pxe.forge`.
Omit the static fallback from this manual loop only when none of these URLs uses it.
Omit the DNS check when the URL's host is a literal IP address. An unused
`nico-static-pxe.nico` alias does not need to resolve. The reference Helm health
check still expects `carbide-static-pxe.forge` when it verifies Unbound DNS.
Refer to the [Scout Static Boot Asset Server reference](../configuration/dns-service-endpoints.md#nico-static-pxenico---static-boot-asset-server)
for URL selection.

```bash
for name in carbide-api.forge carbide-pxe.forge carbide-static-pxe.forge \
            unbound.nico otel-receiver.forge; do
    printf "%-30s -> %s\n" "$name" "$(dig +short "$name" @<UNBOUND_VIP> || echo 'FAILED')"
done

# Stock agent: DNS supplies DPU-local NTP fallback for families without a site-configured address.
# A supplies the IPv4 fallback; AAAA supplies the DHCPv6 option-56 fallback.
dig +short A carbide-ntp.forge @<UNBOUND_VIP>
dig +short AAAA carbide-ntp.forge @<UNBOUND_VIP>
```

NTP is checked separately because stock agents query the exact
`carbide-ntp.forge` name. Do not derive it by replacing only the TLD. If the
deployed agent has custom source changes, confirm the hostname it queries and
use that exact name in both commands. The loop checks A records; for IPv6 Scout
endpoints, check AAAA records for the selected hostname instead. When
`siteConfig.ntp_servers` has no valid IPv6 entry and you need dual-stack NTP
service through DPU-local DHCP, the explicit AAAA query must also return at
least one address. Otherwise, the DPU-local server has no IPv6 NTP address to
advertise through DHCPv6 option 56.
A `FAILED` or empty result for a required record type needs investigation:
check resolver reachability and the hostname's authoritative records or
forwarding configuration. Custom Scout hostnames do not necessarily use
`local_data.conf`. If your environment also runs a SOCKS5 proxy, extend the
loop with `socks.forge` for stock agents or `socks.nico` for rebranded images.

**Confirm reachability on the expected ports:**

```bash
# nico-api gRPC (TLS handshake)
openssl s_client -connect carbide-api.forge:443 </dev/null 2>/dev/null | grep -E '^(subject|Verify)'

# nico-pxe
curl -sf --max-time 5 http://carbide-pxe.forge/metrics -o /dev/null && echo OK || echo FAILED

# unbound recursing externally
dig +short +timeout=3 example.com @unbound.nico
```

A successful external recursion via `unbound.nico` confirms both DHCP option 6 (clients learn the resolver) and `unbound`'s recursion policy are correct.

### 3.5 IPv6 Connections from Core to Dependencies

Core's PostgreSQL, Vault, and OpenTelemetry endpoints can use DNS names or IPv6
literals. Publish AAAA records only for reachable IPv6 listeners. For a
dual-stack name, configure the dependency and network policy for both advertised
families; a Kubernetes Service address alone does not establish that the backend
process listens on that family.

- **PostgreSQL:** Set the Core database ConfigMap's `DB_HOST` to a bare address,
  such as `2001:db8::10`. When configuring the binary directly with a complete
  `database_url`, bracket the IPv6 host:

  ```text
  postgres://USER:PASSWORD@[2001:db8::10]:5432/DB
  ```

- **Vault:** For credentials, Core uses `VAULT_ADDR`, populated from the shared
  configuration's `VAULT_SERVICE` by the Core Helm chart. Selecting
  `backend = "dedicated_vault"` in `[certificates]` uses the `address` from
  `[certificates.dedicated_vault]` for a separate certificate Vault, without
  falling back to `VAULT_ADDR`. Use bracketed URLs for either endpoint, such as
  `https://[2001:db8::11]:8200`.
- **OpenTelemetry:** `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` overrides Core's
  `[tracing].otlp_endpoint`. For an OTLP/gRPC listener without TLS, use a
  bracketed URL such as `http://[2001:db8::12]:4317`.

The Core deployment and migration startup commands bracket IPv6 database hosts
when constructing PostgreSQL URLs. Core then normalizes SQLx's parsed host for
the socket connection. Keep the chart/manifests and binary together when using
these [IPv6 database URL changes](https://github.com/dsx-ai-factory/infra-controller/pull/6071).
Full URLs for Vault and the collector must already contain brackets around
literal IPv6 addresses; DNS names do not take brackets.

For TLS endpoints, trust the issuing CA and include the configured DNS name or IP
address in the server certificate's subject alternative names. Vault verifies
the server certificate. Core's runtime database pool uses `sslmode=require` when TLS
configuration is present and enforcement has not been disabled; this must not be
interpreted as hostname verification. The Helm migration Job separately uses
`migrationJob.sslMode`, which defaults to `require` and can be set to
`verify-full` for certificate and hostname verification. The qualification's
PostgreSQL exchange uses `verify-full`; it does not exercise the runtime pool's
TLS policy. See [Tracing](../observability/tracing.md)
for collector configuration and trace enablement.

The repeatable [dependency network qualification](https://github.com/dsx-ai-factory/infra-controller/blob/main/dev/deployment/dependency-network/README.md) exercises real
PostgreSQL, Vault, and collector exchanges through Core's production client
helpers. It covers IPv6 literals, AAAA-only names, an IPv6-only client network,
dual-stack names with either family refusing connections, and missing DNS. It
complements the [literal-address regression tests](https://github.com/dsx-ai-factory/infra-controller/pull/6604)
under [dependency connectivity qualification](https://github.com/dsx-ai-factory/infra-controller/issues/5403).
It does not establish family preference, fallback time through silent packet
drops, or a site's Kubernetes routing and authentication configuration. Check
resolution and real service operations from the consuming workload during
rollout; DNS lookup success alone does not prove authentication, a database
query, or collector receipt of a trace.

---

## 4. End-to-end Day 0 Checklist

Use this checklist across the Day 0 rollout. Complete the configuration and
infrastructure prerequisites before powering on the first host BMC. Complete
the runtime checks as the first managed endpoints come online and before
expanding the rollout to the rest of the fleet:

- [ ] Ensure `[pools.lo-ip]` has addresses for managed DPUs. When `fnn.use_vpc_vrf_loopback` is enabled, also size `[pools.vpc-dpu-lo]` for one address per distinct (DPU, VPC) pair.
- [ ] `siteConfig` network definitions follow the [Initial Network Configuration](#initial-network-configuration) requirements, including a gateway whenever an IPv4 prefix is present.
- [ ] Each required physical segment declared in `[networks.<name>]`:
      `underlay` capacity for every DPU BMC/OOB pair and isolated host BMC, and
      `hostinband` capacity for every shared host BMC and host OS NIC on a host
      without managed DPUs.
- [ ] `initial_domain_name` set in `siteConfig`.
- [ ] `dhcp_servers` set in `siteConfig` (or left as `[]`).
- [ ] Reachable IPv4 or IPv6 addresses set in `siteConfig.ntp_servers` if NICo should configure host BMC NTP during pre-ingestion.
- [ ] For relay-facing Kea DHCPv4, reachable IPv4 NTP addresses set in `siteConfig.ntp_servers` or in the `nico-dhcp.config.kea.hookParameters.ntpServer` fallback. For DPU-local DHCPv4, use `siteConfig.ntp_servers` or A records for the hostname queried by the deployed agent.
- [ ] For relay-facing Kea DHCPv6 that advertises NTP, reachable IPv6 addresses set in `nico-dhcp.dhcp.v6NtpServers`. For DPU-local DHCPv6 that advertises NTP, the hostname queried by the deployed agent has AAAA records for reachable IPv6 NTP addresses.
- [ ] `expected_machines.json` uploaded for every host; a Fixed `host_bmc`
      interface or compatible top-level `bmc_ip_address` configured for any
      host that needs a predefined BMC IP.
- [ ] Every BMC-facing network, and every host-facing network for a host without
      managed DPUs, configured with DHCP relay for each address family in use.
      DHCPv4 relays use `nico-dhcp-external`. DHCPv6 relays use the separate
      `nico-dhcp6-external` IPv6 VIP.
- [ ] LoadBalancer VIPs assigned for `nico-api`, DHCPv4 (`nico-dhcp-external`), optional DHCPv6 (`nico-dhcp6-external`), `nico-pxe`, `nico-dns` (one per replica), `nico-ssh-console-rs`, and `unbound`.
- [ ] `unbound`'s `local_data.conf` ConfigMap contains A records for
      `carbide-api.forge` and `carbide-pxe.forge` (`nico-api.nico` and
      `nico-pxe.nico` for rebranded images), `unbound.nico`, and the OTel
      receiver hostname set by `otlpSiteEndpoint` (default
      `otel-receiver.forge`).
      The resolver can also resolve each hostname used by Scout's effective
      full-image, update, and bootstrap-CA URLs in the required address family. An unused
      `nico-static-pxe.nico` alias is optional. Include A records for the exact
      NTP hostname queried by the deployed agent for its DPU-local DHCPv4
      fallback, and AAAA records for its DPU-local DHCPv6 option-56 fallback,
      for each address family in use (`carbide-ntp.forge` for stock agents).
- [ ] `nico-dns` zone for `initial_domain_name` is delegated from upstream DNS, or `unbound` forwards the zone to the `nico-dns` VIPs.
- [ ] `unbound.nico` resolves every NICo service hostname (verified with the `dig` loop in [section 3.4](#34-how-to-verify-dns-is-working)).
- [ ] Select the bootstrap-CA mode intentionally.
- [ ] For non-DPF `embedded`, deploy site-specific artifacts built with `BOOTSTRAP_CA_PATH`, verify their integrity, and enforce Secure Boot or an equivalent trusted boot chain.
- [ ] For non-DPF `mounted`, verify that provisioning installs a valid bundle at `/opt/forge/forge_root.pem` on every DPU and that each DPU authenticates the NICo API without TLS errors.
- [ ] For DPF `mounted`, verify that the selected Secret or ConfigMap and key exist in the `dpu-agent` workload namespace of every target DPU cluster. After the pods start, verify that every DPU agent pod installs `/opt/forge/forge_root.pem` and authenticates the NICo API without TLS errors.
- [ ] When pinning a root, the NICo API TLS handshake includes the issuing intermediate certificate.
- [ ] `nico-dhcp` logs show DISCOVER → OFFER for a test BMC power-on.

When every item is checked, proceed to [Ingesting Hosts](ingesting-hosts.md).

---

## Related Pages

- [Network Prerequisites](../getting-started/prerequisites/network.md) — VNI/ASN/IPv4 sizing, BGP/EVPN, route targets, switch configuration.
- [BMC and Out-of-Band Setup](../getting-started/prerequisites/bmc-oob-setup.md) — physical management networks, DHCP relay setup, BMC credentials.
- [IP Resource Pools](../manuals/networking/ip_resource_pools.md) — `lo-ip` / `vpc-dpu-lo` semantics, sizing, `nico-admin-cli resource-pool grow`.
- [Quick Start Guide](../getting-started/quick-start.md) — the install flow that consumes the configuration described here.
- [Reference Installation](../getting-started/installation-options/reference-install.md) — pointers to the manual, manifest-level install and troubleshooting references.
- [Ingesting Hosts](ingesting-hosts.md) — `expected_machines.json` schema and upload commands.
- [DNS Service Endpoints](../configuration/dns-service-endpoints.md) - canonical reference for NICo service hostnames, ports, and hardcoded-vs-configurable status.
