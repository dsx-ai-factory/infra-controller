# VPC Network Virtualization

This page explains how VPC network virtualization connects instances
within a VPC and between instances and the internet. It ties together VNI pools, IP pools, BGP
configuration, routing profiles, and DPU behavior into a single end-to-end picture.

Refer to this page when diagnosing connectivity failures, planning a new site deployment, or
explaining the system to a network team.

**Related pages**

- [VPC Routing Profiles](vpc_routing_profiles.md) — profile configuration reference and
  troubleshooting
- [VNI Resource Pools](vni_resource_pools.md) — VNI pool configuration
- [IP Resource Pools](../networking/ip_resource_pools.md) — IP pool configuration
- [Network Prerequisites](../../getting-started/prerequisites/network.md) — underlay and EVPN prerequisites
- [DPU Configuration](../../dpu-management/dpu_configuration.md) — declarative DPU config flow
- [Flat VPCs and Zero-DPU Hosts](flat_vpcs_zero_dpu.md) — the operator-managed
  alternative for hosts without a NICo-managed DPU (no DPU overlay)

---

## The Full Picture

The following diagram shows the routed FNN data plane. Each DPU maintains a separate VRF
for each FNN VPC used by its host or service interfaces. Routes flow between VRFs and the fabric via BGP EVPN.

```text maxLines={0}
┌─────────────────────────────────────────────────────────────────────────┐
│  Site controller (NICo API)                                             │
│                                                                         │
│  API server config                                                      │
│    asn              ──────────────────────────────► DPU BGP ASN pool    │
│    datacenter_asn   ───────────────────► native VPC route-target ASN    │
│                                                                         │
│  fnn config                                                             │
│    routing_profiles[EXTERNAL/INTERNAL/…]                                │
│      route_target_imports                                               │
│      route_targets_on_exports                                           │
│      leak_* flags                                                       │
│    additional_route_target_imports                                      │
│    common_internal_route_target (optional)                              │
└──────────────────────┬──────────────────────────────────────────────────┘
                       │ configuration poll (every 30 seconds)
                       ▼
┌─────────────────────────────────────────────────────────────────────────┐
│  DPU (BlueField, running HBN / Cumulus Linux)                           │
│                                                                         │
│  loopback (lo-ip pool)     ◄── VTEP for underlay BGP EVPN peering       │
│  per-VPC loopback          ◄── Loopback address in the VPC VRF          │
│    (vpc-dpu-lo pool)                                                    │
│                                                                         │
│  VPC VRF  ◄─── VPC VNI (vpc-vni or external-vpc-vni pool)               │
│    native + peered VPC RT imports: <datacenter_asn>:<imported_vni>      │
│    additional RT imports: from routing profile + fnn config             │
│    export tags: native RT + profile RTs + optional site common RT       │
│    site_fabric_null_routes: distance-250 blackholes in mutual isolation │
│                                                                         │
│  deny_prefixes ACL ──► blocks listed prefixes from tenant traffic       │
└─────────────────────────────────────────────────────────────────────────┘
```

---

## Component Roles

| Component | Pool / Config field | Role |
| --------- | ------------------- | ---- |
| DPU loopback IP | `lo-ip` pool | VTEP address for underlay BGP peering and EVPN sessions with route servers or TOR switches |
| Per-VPC DPU loopback IP | `vpc-dpu-lo` pool | Loopback address on this DPU in the VPC’s VRF |
| VPC VNI | `vpc-vni` pool (internal VPCs) or `external-vpc-vni` pool (external VPCs) | Identifies the VXLAN L3 tunnel and forms the native route-target `<datacenter_asn>:<vpc_vni>` |
| DPU BGP ASN | `fnn-asn` pool | Per-DPU ASN allocated from the pool; used in BGP session setup and route-target construction |
| Site BGP ASN | `asn` in the API server config | Ethernet-virtualization ASN; still present in the config but superseded by per-DPU ASNs |
| Datacenter ASN | `datacenter_asn` in the API server config | The ASN component used when forming route-targets from VNIs: `<datacenter_asn>:<vni>` |
| Routing profile | `fnn.routing_profiles` in the API server config | Defines `route_target_imports`, `route_targets_on_exports`, `route_targets_on_exports_by_prefix`, and leak behavior for a VPC's VRF |
| Common export RT | `fnn.common_internal_route_target` | Optional site-wide tag added to tenant VRF exports independently of the routing profile |
| Additional RT imports | `fnn.additional_route_target_imports` | Extra route-targets imported into every VPC VRF site-wide |
| Deny-prefix ACL | `deny_prefixes` in the API server config | Prefixes tenant instances are not permitted to reach |
| Site fabric prefixes | `site_fabric_prefixes` in the API server config | IP prefixes assigned for tenant use within this site. |
| Site fabric null routes | `site_fabric_null_routes` in the API server config | List of IP prefixes that should receive additional L3 network isolation. Omission inherits `site_fabric_prefixes`. An empty list installs none. Do not combine an effective `/0` null route with `leak_default_route_from_underlay = true` for the same address family because the imported default overrides the equal-prefix blackhole. Open isolation does not install the routes. |

Pool definitions (ranges, prefix sizes) are configured in the API server `pools` section; see
[VNI Resource Pools](vni_resource_pools.md) and
[IP Resource Pools](../networking/ip_resource_pools.md).

### Why `datacenter_asn` and `asn` are separate

NICo uses `datacenter_asn` for native VPC route targets (`<datacenter_asn>:<vpc_vni>`).
Configure the fabric to use that ASN for those targets.

`asn` is a site-wide fallback ASN inherited from the earlier
Ethernet Virtualizer model. Each DPU is now allocated a unique ASN from the `fnn-asn` pool for
VRF and BGP session use. The `asn` field is still present and used for DPU-to-host DHCP behavior.
Do not conflate the two.

Both values must agree with the network team's deployment. A mismatch causes route-targets that
NICo programs to differ from those the network devices import, resulting in a black hole.

---

## How a DPU Gets Its Configuration

The DPU agent polls NICo for its network configuration every 30 seconds. The response is
assembled from the configured pools, routing profiles, and site settings, and contains everything
the DPU needs to configure its VRFs, BGP sessions, and VTEPs.

The handler proceeds as follows:

1. **Load the managed host snapshot** from the database. NICo can return
   `NOT_FOUND` for an unknown DPU. Refer to [Failed configuration lookups](#failed-configuration-lookups).
1. **Determine `use_admin_network`**. The DPU is placed on the admin network when no instance is
   allocated, when the instance has no interfaces configured for this DPU, or when the host is in
   specific transient lifecycle states.
1. **Resolve the routing profile**. When an instance is allocated, the VPC's routing profile is
   looked up in `fnn.routing_profiles`. If the profile name is not defined there, the DPU
   configuration call fails.
1. **Allocate or retrieve the per-VPC loopback IP** from `vpc-dpu-lo` when `fnn.use_vpc_vrf_loopback` is enabled.
1. **Build tenant interface configs**, including VLAN IDs, VNI, gateway, prefixes, and the FQDN
   derived from the instance hostname or its IP address.
1. **Assemble the response**, including:
   - BGP ASN (per-DPU from `fnn-asn` pool)
   - DPU loopback IP from the `lo-ip` pool
   - DHCP server addresses and route server addresses
   - `deny_prefixes` ACL data and the effective site-isolation prefixes in `site_fabric_null_routes`
   - `datacenter_asn`
   - The resolved `routing_profile` (imports, exports, leak flags)
   - `additional_route_target_imports`
   - VPC VNI

The DPU applies the received configuration to HBN via NVUE and reports back to NICo. NICo marks
the instance as ready only after the DPU confirms the configuration has been applied. See
[DPU Configuration](../../dpu-management/dpu_configuration.md) for the full lifecycle.

---

## Default Isolation: The Admin Overlay

NICo guarantees that a managed host never carries tenant traffic unless an explicit tenant
configuration places it into a VPC. A "default VPC" in the cloud-provider sense — a system-created
VPC that every tenant inherits — does not exist. Tenants get the VPCs an operator (or the tenant
API) creates for them; absent any such VPC, an instance has no place to send tenant traffic.

The guarantee is upheld by an **admin overlay** that is separate from every tenant VPC, and by a
fail-closed default when no configuration is available at all.

### The admin VPC and admin segments

During site initialisation NICo creates an admin VPC together with a set of admin network
segments. These are not tenant-visible and exist only to give the DPU somewhere safe to attach a
host before, between, and after tenant allocations. The admin VPC follows the same VPC / VRF
mechanics as any tenant VPC — it has its own VRF on each DPU, its own VNI, and its own routing
profile — but it is reserved for NICo's own use.

### `use_admin_network`

When the API server assembles `ManagedHostNetworkConfig` for a DPU, it sets
`use_admin_network = true` whenever any of the following hold:

- The host has no instance allocated.
- The instance has no interfaces configured for this DPU.
- The host is in a transient lifecycle state (provisioning, repair, termination) in which tenant
  traffic must not flow.

With `use_admin_network = true`, only the primary DPU configures a host-facing admin port.
Secondary DPUs omit that port. A secondary DPU can still have service interfaces in their own
VRFs. See [Network Cleanup](../../operations/tenant-lifecycle-cleanup.md#network-cleanup-between-tenants)
for the release behavior of each network mode and interface role.

<a id="isolated-mode-fail-closed"></a>

### Failed configuration lookups

The DPU agent retains any previously accepted configuration and retries a
failed `GetManagedHostNetworkConfig` request, including after a `NOT_FOUND`
response. Refer to [Host isolation](../../dpu-management/dpu_configuration.md#host-isolation)
for details.

### Termination guard

During normal release, each managed DPU must report the desired admin network configuration
version. The controller checks for blocking host health alerts separately. For the release
gates and verification commands, see
[Network Cleanup (Between Tenants)](../../operations/tenant-lifecycle-cleanup.md#network-cleanup-between-tenants).

For the per-fabric isolation story across Ethernet, InfiniBand, and NVLink, see
[Network Isolation](../network_isolation.md).

---

## Intra-VPC Connectivity

With the default VpcPrefix `attachment=L3`, an FNN VPC is a routed L3 overlay.
Each IPv4 instance interface has its own `/31` point-to-point link to its DPU:
the even address is the DPU gateway and the odd address is the host. A shared
VPC prefix is an allocation pool, not a shared L2 subnet. For VM mix-mode,
`attachment=L2` instead provisions one stretchable Tenant segment (VLAN and
L2VNI) so multiple Instance VFs that select the same prefix share an L2 domain;
see [Network Isolation](../network_isolation.md) and
[VpcPrefix attachment L2|L3](../../design/vpc-prefix-attachment-l2/README.md).
The fabric must provide the underlay and EVPN connectivity described in
[Network Prerequisites](../../getting-started/prerequisites/network.md).

The flow:

1. A tenant instance boots on a managed host. The DPU receives a configuration that places the host interface into the VPC VRF, identified by the VPC VNI.
1. The DPU redistributes the connected `/31` into BGP and exports it into the fabric as an EVPN type-5 prefix, tagged with the VPC's native route-target: `<datacenter_asn>:<vpc_vni>`. Ordinary instance connectivity does not require a BGP daemon in the host OS.
1. Every other DPU that has an instance in the same VPC imports that same route-target (it is the per-VPC default import) and installs the prefix in its local copy of the VPC VRF.
1. A packet to a remote instance goes to the local DPU gateway, crosses the fabric in VXLAN to the remote DPU VTEP, and is routed onto the destination's `/31`. Return traffic uses the reverse routed path. Both directions must pass any applicable NSGs and site policy.

For example, host A at `192.0.2.1/31` uses DPU gateway `192.0.2.0`, while host B at `192.0.2.3/31` uses DPU gateway `192.0.2.2`. A sends traffic for B to its gateway without ARPing for B. The advertised connected prefixes are `192.0.2.0/31` and `192.0.2.2/31`, not host `/32` routes. DPU loopback `/32`s serve a separate purpose: reaching the tunnel endpoints.

```mermaid
flowchart TB
    hostA["Host A<br/>192.0.2.1/31"]
    dpuA["DPU A<br/>Gateway: 192.0.2.0<br/>VPC VRF and VTEP"]
    dpuB["DPU B<br/>Gateway: 192.0.2.2<br/>VPC VRF and VTEP"]
    hostB["Host B<br/>192.0.2.3/31"]

    hostA -->|"192.0.2.0/31 link"| dpuA
    dpuA -->|"VXLAN across the routed fabric"| dpuB
    dpuB -->|"192.0.2.2/31 link"| hostB
```

Both hosts belong to the same VPC. The arrows follow a packet from A to B. Replies use the same links in reverse. The DPUs exchange the connected prefixes through EVPN.

Host BGP is useful for additional application routes, such as Kubernetes service VIPs. See [BGP Peering](../networking/bgp_peering.md). Cluster software must support routed node connectivity or supply its own overlay, rather than assume L2 adjacency. Kubernetes installation, CNI selection, and control-plane HA belong to the platform consuming NICo. See [Scope and Boundaries](../../overview/scope-and-boundaries.md).

For ingress, VPC peering, and storage outside NICo-managed DPUs, see [Tenant Connectivity and Shared Services](tenant_connectivity.md).

The connected-prefix redistribution and route-target imports are rendered by the [FNN DPU template](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/agent/templates/nvue_startup_fnn.conf).

### Site-wide additional route-target imports

`fnn.additional_route_target_imports` injects extra route-targets into every VPC VRF across the
entire site, regardless of the VPC routing profile. For the choice between site-wide and per-profile
imports of control-plane service routes, refer to the [NICo service VIP reachability](vpc_routing_profiles.md#nico-service-vip-reachability) section.

---

## Internet Connectivity

A default route in the VPC VRF provides general internet reachability for destinations without
a more-specific route. There are three mechanisms by which this can happen. The correct choice depends on the
site's network deployment model and must be agreed between the NICo operator and the network team.

### Mechanism 1: Explicit route-target import in the routing profile

The routing profile specifies `route_target_imports`. The network advertises a default route
tagged with one of those route-targets. The DPU imports it into the VPC VRF.

Configure this in `fnn.routing_profiles.<name>.route_target_imports`:

```toml
[fnn.routing_profiles.EXTERNAL]
internal = false
access_tier = 2
route_target_imports = [
    { asn = 11414, vni = 50700 },   # example RT carrying only the gateway's default route
]
route_targets_on_exports = [
    { asn = 11414, vni = 50500 },   # common external tenant RT for return routes
]
leak_default_route_from_underlay = false
leak_tenant_host_routes_to_underlay = false
```

This is the most explicit mechanism and is preferred when the network team operates a dedicated
gateway VRF that exports a default route with a known route-target.

The default-route RT (`11414:50700` here) must be different from the common tenant export RT (`11414:50500`). If tenants import their common export RT, they also import each other's routes. Choose a default-only RT with the network team and ensure the gateway exports only the intended default under it.

### Mechanism 2: Default route injection via the native VPC route-target

The network advertises a default route tagged with `<datacenter_asn>:<vpc_vni>`. Because the VPC
automatically imports its own native route-target, the default route lands in the VRF without any
`route_target_imports` entry in the profile.

This mechanism relies on `datacenter_asn` and the VPC VNI matching what the network device
programs. It is operationally simpler for the NICo side but requires the network team to track
per-VPC VNIs.

### Mechanism 3: `leak_default_route_from_underlay`

`leak_default_route_from_underlay` instructs the DPU to leak the default route from the underlay
(default VRF) directly into the tenant VRF, bypassing BGP route-target mechanics entirely.

When to use this:

- The underlay already has a default route and the site lacks a BGP gateway VRF to advertise one
  into the EVPN fabric.
- The deployment is small or development-grade and full EVPN route-target coordination is not
  warranted.

When not to use this:

- Multi-tenant deployments where internet-bound traffic must be filtered or metered per VPC.
- Sites where tenant VRF isolation from the underlay is a security requirement.
- Deployments where the underlay default route changes frequently and the tenant VRFs should not
  follow it automatically.

```toml
[fnn.routing_profiles.EXTERNAL]
internal = false
access_tier = 2
route_target_imports = []
route_targets_on_exports = []
leak_default_route_from_underlay = true   # use underlay default route
leak_tenant_host_routes_to_underlay = false
```

---

## Controlled Route Leaking

The following fields in the routing profile configuration provide fine-grained control over what
crosses the boundary between the tenant VRF and the underlay.

### `leak_tenant_host_routes_to_underlay`

When `true`, the DPU leaks per-host routes from the tenant VRF into the underlay (default VRF).
This is required when the network must route return traffic directly to instances rather than
relying on an aggregate. Enable this when the network team cannot install a covering aggregate
for instance IPs.

### `tenant_leak_communities_accepted`

When `true`, the DPU honors BGP community tags set by the host OS on routes it advertises to the
DPU. Routes carrying the accepted communities are leaked from the tenant VRF into the underlay.
This allows a sophisticated tenant application to selectively announce specific prefixes to the
fabric (for example, when running a gateway workload or BYOIP scenarios).

### `accepted_leaks_from_underlay`

An explicit prefix list that controls which prefixes may be leaked from the underlay (default VRF)
into the tenant VRF. This is more granular than `leak_default_route_from_underlay`: the operator
lists specific prefixes (for example, management subnets or service VIPs) that the tenant VRF
needs, without opening the full underlay default route.

```toml
[fnn.routing_profiles.INTERNAL]
internal = true
access_tier = 1
route_target_imports = []
route_targets_on_exports = []
leak_default_route_from_underlay = false
leak_tenant_host_routes_to_underlay = false
accepted_leaks_from_underlay = [
    { prefix = "10.128.0.0/16" },   # service VIP range
]
```

---

## Export Route-Targets and Return-Path Reachability

When the DPU advertises routes from a VPC into the fabric, it tags them with:

1. The VPC's native route-target: `<datacenter_asn>:<vpc_vni>`
1. Any route-targets listed in `route_targets_on_exports` for the VPC's effective routing profile, including per-VPC overrides
1. Targets from every matching `route_targets_on_exports_by_prefix` rule in that profile. These conditional targets apply only to already eligible type-5 exports. Refer to [conditional export route targets](vpc_routing_profiles.md#conditional-export-route-targets) for per-profile limits and final DPU configuration size checks.
1. The optional site-wide `fnn.common_internal_route_target`, when configured

The profile's export RTs can be shared by many VPCs. For example, an internal profile can tag all its tenant routes with `:50200`, while an external profile uses `:50500`. A storage or gateway VRF can import those common RTs to learn return routes without tracking each VPC's native RT. Exporting a common RT does not make tenant VPCs import it. Imports are configured separately.

`fnn.common_internal_route_target` is an optional `{ asn, vni }` object with unsigned 32-bit fields. Set both values explicitly to match the network's RT plan. Omitting the object adds no site-wide tag. Despite the setting's name, the DPU template adds it to every tenant VRF it renders without checking the profile's `internal` flag. Per-VPC profile overrides do not remove it. See the [FNN DPU template](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/agent/templates/nvue_startup_fnn.conf) for the export and import lists.

The network device VRFs must import the route-targets present on VPC routes to see those routes and return traffic to instances. If they do not, the overlay routing table appears correct from the VPC side but external hosts cannot reach instances — the same symptom as no internet access.

This is the most common cause of one-way connectivity: the instance can send packets out, but responses are dropped because the network cannot route back.

**Diagnostic question to ask the network team**: Does the network VRF import at least one RT carried by the VPC's routes? Check the VPC's native RT, `route_targets_on_exports` from its effective profile (including per-VPC overrides), targets from matching `route_targets_on_exports_by_prefix` rules, and `fnn.common_internal_route_target` when configured.

See [VPC Routing Profiles — Troubleshooting: No Internet Access](vpc_routing_profiles.md#troubleshooting-example-no-internet-access-in-a-vpc) for the full troubleshooting procedure.

---

## VNI Pool Selection: Internal vs. External VPCs

When a VPC is created, the VNI pool is selected automatically based on the routing profile's
`internal` flag:

- `internal = true` → allocates from the `vpc-vni` pool
- `internal = false` → allocates from the `external-vpc-vni` pool

The separation of pools allows operators to reserve distinct VNI ranges for internal and external
VPCs, which can simplify route-target policy on network devices (for example, applying a blanket
import for all external-VPC route-targets from a known VNI range).

See [VNI Resource Pools](vni_resource_pools.md) for pool sizing and configuration.

---

## Configuration Checklist for a New Site

Use this checklist when configuring VPC network virtualization for a new site. Complete each step in order and confirm
with the network team before proceeding to the next.

<Steps toc={true}>
<Step title="Agree on BGP parameters with the network team">

- [ ] Determine `datacenter_asn` — the ASN used in route-target construction.
- [ ] Determine VNI ranges for internal VPCs (`vpc-vni` pool) and external VPCs
      (`external-vpc-vni` pool).
- [ ] Determine the route-target the network will advertise for the default route.

</Step>
<Step title="Configure IP pools">

- [ ] Define the `lo-ip` pool for DPU loopback IPs. One IP per DPU.
- [ ] When `fnn.use_vpc_vrf_loopback` is enabled, size `vpc-dpu-lo` for one address per distinct (DPU, VPC) pair.
- [ ] Define the `fnn-asn` pool for per-DPU BGP ASNs. One ASN per DPU.

Refer to [IP Resource Pools](../networking/ip_resource_pools.md) for sizing guidance.

</Step>
<Step title="Configure VNI pools">

- [ ] Define the `vpc-vni` pool for internal VPCs.
- [ ] Define the `external-vpc-vni` pool for external VPCs (if the site serves external tenants).

Refer to [VNI Resource Pools](vni_resource_pools.md) for pool sizing guidance.

</Step>
<Step title="Configure API server fields">

In the API server configuration file:

```toml
asn = <site-asn>
datacenter_asn = <datacenter-asn>        # ASN for native VPC route targets

[fnn]
additional_route_target_imports = [
    { asn = <controller-routes-asn>, vni = 50100 },   # site-controller VIPs
]

[fnn.routing_profiles.EXTERNAL]
internal = false
access_tier = 2
route_target_imports = [
    { asn = <datacenter_asn>, vni = <internet-rt-vni> },
]
route_targets_on_exports = [
    { asn = <datacenter_asn>, vni = 50500 },
]
leak_default_route_from_underlay = false
leak_tenant_host_routes_to_underlay = false

[fnn.routing_profiles.INTERNAL]
internal = true
access_tier = 1
route_target_imports = []
route_targets_on_exports = [
    { asn = <datacenter_asn>, vni = 50200 },
]
leak_default_route_from_underlay = false
leak_tenant_host_routes_to_underlay = false
```

Replace placeholder values with site-specific values agreed with the network team. Use the ASN and number that the controller-side VRF exports
for the service VIPs; the ASN can differ from `datacenter_asn`. The route-target numbers `:50100`, `:50200`, and `:50500` are conventional;
refer to the [Network Prerequisites](../../getting-started/prerequisites/network.md#route-targets) section for the full route-target table.

</Step>
<Step title="Confirm network device configuration">

Have the network team confirm:

- [ ] Network device VRFs import an RT carried by each external VPC's routes. Check the [full export policy](#export-route-targets-and-return-path-reachability).
- [ ] Network device VRFs export a default route tagged with either:
  - the route-target listed in `route_target_imports` for each VPC profile that needs internet
    access, or
  - `<datacenter_asn>:<vpc_vni>` for each external VPC (native route-target injection), or
  - a default route is reachable in the underlay (if using `leak_default_route_from_underlay`).
- [ ] Network-device VRFs that need to reach the site-controller VIPs import the
      full target used in the [service VIP export policy](vpc_routing_profiles.md#advertise-the-vip-routes).
- [ ] DPU loopback prefixes from the `lo-ip` pool are reachable from all other DPUs (full mesh or
      aggregate).

</Step>
<Step title="Verify end-to-end">

After site bring-up:

1. Create a tenant with an `EXTERNAL` routing profile.
1. Create a VPC for that tenant.
1. Allocate an instance.
1. From within the instance, confirm:
   - Intra-VPC connectivity to another instance in the same VPC.
   - Internet reachability (for example, `curl` to an external address).
1. Confirm that the DPU agent health check shows all BGP sessions established.

</Step>
</Steps>

---

## Troubleshooting

For routing-profile-specific troubleshooting, see
[VPC Routing Profiles](vpc_routing_profiles.md), which covers:

- `RoutingProfile not found` errors during VPC creation
- No internet access in a VPC
- Return-path reachability failures

**Common configuration mismatches to check first:**

| Symptom | Likely cause |
|---|---|
| VPC creation fails with `NOT_FOUND` | Routing profile name is not defined in `fnn.routing_profiles` |
| DPU reports no BGP sessions | `datacenter_asn` or `fnn-asn` pool mismatch; route servers not reachable |
| Intra-VPC connectivity works but internet access fails | `route_target_imports` missing or network not advertising the expected route-target |
| Internet access works but no return traffic | Network VRF has no matching import for the VPC's [export RTs](#export-route-targets-and-return-path-reachability) |
| All connectivity fails after adding a second VPC | VNI pool exhausted; check pool capacity in [VNI Resource Pools](vni_resource_pools.md) |
| `vpc-dpu-lo` allocation error | For Integrated `ResourceExhausted` (`pool vpc-dpu-lo-ip`), check eligible capacity in `vpc-dpu-lo`. For `FailedPrecondition`, read the details. A busy DPU or outstanding allocation can clear on a later poll. Refer to [IP Resource Pools](../networking/ip_resource_pools.md#vpc-dpu-lo--vpc-dpu-loopback-ips). |
