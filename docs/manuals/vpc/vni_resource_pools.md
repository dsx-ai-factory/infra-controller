# VNI Resource Pools

This page explains how VNI resource pools work in NICo, which named pools exist, how they are
configured, how to size them correctly, and how to inspect and extend them at runtime.

This page is intended for operations engineers who are deploying or growing a site and need to
configure the API server's resource pools correctly.

## Related documentation

- `docs/manuals/vpc/vpc_routing_profiles.md` — how the `internal` flag on a routing profile
  determines which VNI pool is used
- `docs/getting-started/prerequisites/network.md` — site-wide networking prerequisites, including
  general VNI and ASN allocation guidance
- `docs/manuals/networking/ip_resource_pools.md` — IP resource pool configuration
- `docs/manuals/vpc/vpc_network_virtualization.md` — end-to-end VPC network virtualization
  overview that ties VNI pools, IP pools, and routing profiles together

---

## What VNIs are used for

Each VPC is assigned one VNI from a resource pool at creation time. That VNI serves two purposes.

**VXLAN tunnel identifier.** The VNI identifies the L3VPN VXLAN tunnel associated with the VPC's
overlay network. All traffic within the VPC is encapsulated using this identifier.

**Native BGP EVPN route-target.** The VPC's VNI is used to construct the VPC's native
route-target in the form `<datacenter_asn>:<vpc_vni>`. This route-target governs which routes are
imported and exported for the VPC through BGP EVPN. This is the mechanism by which routing
profiles and route-target configuration take effect.

Because the VNI feeds directly into the route-target, coordinate VNI ranges with the network team before a site goes live. The allocator permits values to overlap across pools, but an overlap between `vpc-vni` and `external-vpc-vni` blocks a routing-profile transition between those pools. Keep their ranges distinct and coordinate them with other uses of VNIs on the site.

A supported FNN VPC can change to a routing profile that uses the other VNI pool. Core selects a destination VNI and retains the previous allocation until the operator explicitly releases it after verifying convergence. Refer to [Changing a VPC Routing Profile](changing_vpc_routing_profiles.md) for prerequisites and the procedure. Core blocks VPC deletion while an inactive allocation remains retained.

---

## Named pools

### VPC pools

These two pools cover the VPCs. The selection between them is made
automatically at VPC creation time based on whether the resolved routing profile has `internal =
true` or `internal = false`. See `docs/manuals/vpc/vpc_routing_profiles.md` for how the routing
profile is resolved.

| Pool name | Purpose |
|---|---|
| `vpc-vni` | VNIs for **internal** VPCs — routing profile has `internal = true` |
| `external-vpc-vni` | VNIs for **external** VPCs — routing profile has `internal = false` |

Pool selection is automatic: if the resolved routing profile has `internal = true`, the VNI is
allocated from `vpc-vni`; otherwise it is allocated from `external-vpc-vni`.

The `external-vpc-vni` pool is optional. If it is absent from the configuration and no external
VPCs are created, the API server will start normally. However, if any VPC creation request
resolves to an external routing profile and the pool is not defined, the request will fail with a
resource-exhausted error.

### Additional pools

The following pools are used for other allocation types. They are not covered in detail on this
page but are listed here for completeness.

| Pool name | Purpose |
|---|---|
| `vni` | Per-segment or per-interface VNIs for L2VPN (`ETHERNET_VIRTUALIZER`) network segments |
| `vlan-id` | VLAN IDs for DPU-to-host inband communication |
| `fnn-asn` | Per-DPU BGP ASNs |

---

## Pool configuration

Define pools in `[pools.<name>]` tables in the file selected by `initial_objects_file`. Legacy pool tables in the API server configuration remain accepted but are deprecated. Omitting a backend selects Integrated. Refer to [Resource Pool Backends](../../configuration/resource-pool-backends.md) for configuration sources, selectors, and the gRPC support boundary.

### Schema

```toml
[pools.<name>]
type = "integer"          # required; must be "integer" for VNI pools
ranges = [
  { start = "<value>", end = "<value>" },
  { start = "<value>", end = "<value>", auto_assign = false },
]
```

Each pool entry accepts the following fields.

**`type`** — required. For VNI pools, this must be `"integer"`. The `ipv4` pool type is used for
IP address pools and is not relevant here.

**`ranges`** — a nonempty list of range objects when defining Integrated inventory. Integer pools do not accept `prefix`. These inventory checks run when the definition is applied; an edit to an existing seed is reported as drift without reapplying it. Each range has:

- `start` — the first integer value in the range (inclusive).
- `end` — the last integer value in the range (exclusive). The value at `end` is not included in
  the pool.
- `auto_assign` — optional boolean, defaults to `true`. When `true`, values in this range are
  eligible for automatic allocation. When `false`, values are reserved for explicit requests only.
  During a VPC routing-profile change, an exact VNI request can select a free entry with either
  `auto_assign` setting. Automatic selection uses only automatically assignable entries unless
  the VPC already owns a retained destination allocation, which it reuses.

Multiple ranges form one logical pool. Repeated Integrated values are ignored without changing their original assignment mode. The allocator does not enforce cross-pool value uniqueness; the separate routing-profile transition check rejects overlap between the internal and external VNI pools.

### Example configuration

The following is a representative configuration for a site that uses both internal and external
VPCs.

```toml
[pools.vpc-vni]
type = "integer"
ranges = [{ start = "2024500", end = "2025500" }]

[pools.external-vpc-vni]
type = "integer"
ranges = [{ start = "3024500", end = "3025500" }]
```

This example defines 1,000 VNIs in each pool. Adjust the ranges to match your site's planned VPC
counts plus appropriate headroom.

For development and test environments, much smaller ranges are sufficient:

```toml
[pools.vpc-vni]
type = "integer"
ranges = [{ start = "2024500", end = "2024550" }]
```

---

## Sizing pools

Each VPC normally consumes one active VNI. A VPC with an unreleased routing-profile transition consumes two allocations, one in each pool. Size each pool for its active VPCs, retained allocations from VPCs that changed to the other pool, and headroom for ordinary creation and planned changes.

Use the following approach to determine the required pool size for each pool.

1. Estimate the maximum number of simultaneously active VPCs of each type (internal or external).
1. Add capacity for retained transition allocations and planned changes, then headroom for burst creation.
1. Coordinate the resulting ranges with the network team. VNI values map directly to BGP
   route-targets, so the network team must configure import and export policies that reference the
   same ranges you define in the pool.

The [Network Prerequisites](../../getting-started/prerequisites/network.md) describe the baseline of one VNI per expected VPC. Retained transition allocations require additional capacity in these pools.

**Pool exhaustion.** When a pool is exhausted, VPC creation requests that would draw from that pool fail immediately with a resource-exhausted error. No partial allocations occur. Recover by growing the pool or freeing allocations through normal VPC deletion or verified inactive-VNI release, then retry creation. Do not release an unverified inactive VNI to make space.

For an Integrated integer pool, each range may contain up to 250,000 values. This is not a cap on the accumulated pool size, and integer pools do not accept prefixes. Configure usable VNIs from 1 through 16,777,215. Because `end` is exclusive, a range containing the largest VNI ends at `16777216`. The generic integer seed operation does not enforce these VNI-specific bounds.

---

## Startup behavior

Authoritative startup seeds a new Integrated pool and saves its definition. If the pool still has inventory rows, later seed edits produce a drift warning and leave those rows unchanged. Removing a declaration does not delete its values. Use explicit growth to add capacity without restarting.

A listen-only instance skips seeding and uses existing pools. It can still save a missing Integrated binding for existing inventory, so this mode is not entirely read-only. Refer to [Startup and Growth](../../configuration/resource-pool-backends.md#startup-and-growth) for saved definitions and remote registration readiness. No supported pool operation removes existing eligibility.

---

## Runtime operations

### Listing Pools

Run the following command to inspect resource pools:

```bash
nico-admin-cli resource-pool list
```

Integrated pools report known counts. For provider pools, the status indicates whether Core could obtain counts from the provider. Refer to [Resource Pool Backends](../../configuration/resource-pool-backends.md#inspection-and-monitoring) for metric freshness.

The [pool inspection API](https://github.com/dsx-ai-factory/infra-controller/issues/7138) lists pools that have local inventory or a saved record of which backend they use, ordered by NICo pool name. When inspection returns `Unimplemented` or `PermissionDenied`, the CLI tries the legacy listing. Older servers can reject an unknown method through RBAC before it reaches the gRPC router. The legacy view contains local inventory only: it labels pools `Integrated` and `Known`, omits saved backend names, and cannot show a pool with no inventory rows. If the legacy request also fails, the command fails.

The resource pool table contains the following columns:

| Column | Description |
|---|---|
| Name | NICo's logical pool name |
| Backend | Allocator type, `Integrated`, `gRPC`, or `PostgreSQL`, followed by the backend name saved for the pool in parentheses when present |
| Remote Pool | Name used to look up the pool at its backend; Integrated pools repeat `Name` |
| Min | Lowest value in stored local inventory, allocated or free; blank when absent |
| Max | Highest value in stored local inventory, allocated or free; blank when absent |
| Size | Total allocated and free values when statistics are known; otherwise `Unknown` or `Unavailable` |
| Used | Allocated values, with a rounded whole-number usage percentage when `Size` is greater than zero |
| Status | `Known`, `Unknown`, or `Unavailable`, as described below |

Use `Status` to interpret the counts:

- `Known`: NICo obtained valid counts. An empty pool has `Size` and `Used` equal to `0`. There is no percentage because total capacity is zero.
- `Unknown`: Both count cells display `Unknown`. Postgres does not report statistics. Core can return this status without contacting the provider database. For gRPC, the `Stats` request returned `Unimplemented`, which can also indicate the wrong service endpoint.
- `Unavailable`: NICo could not read or validate the statistics, for example because no accepted pool definition exists or the provider cannot be reached. Both count cells display `Unavailable`.

Unknown and unavailable counts have no percentage because total capacity is unknown. When a diagnostic is available, the command writes it to standard error as `<pool-name>: <message>`. A failed statistics observation for one pool does not prevent other rows from being displayed or make the command exit unsuccessfully. A failure of the listing request itself does make the command fail.

`Min` and `Max` are blank for an empty Integrated pool or a remote pool. Remote allocation ranges do not describe observed inventory bounds. Remote counts apply to the pool definition the provider accepted. `Size` and `Used` include both automatic and manual allocation values: a pool can still have free manual values after its automatic values are used up.

This excerpt from a captured test run shows a pool named `local` with 2 of its 10 values allocated:

```text
+-------------+---------------+-------------+-----+-----+-------------+-------------+-------------+
| Name        | Backend       | Remote Pool | Min | Max | Size        | Used        | Status      |
+=============+===============+=============+=====+=====+=============+=============+=============+
| local       | Integrated    | local       | 1   | 10  | 10          | 2 (20%)     | Known       |
+-------------+---------------+-------------+-----+-----+-------------+-------------+-------------+
```

Monitor `Used` when `Status` is `Known`, and grow the required allocation range before it is exhausted. VPC creation fails when the selected pool has no eligible free value. If no pools are returned, the command prints `No resource pools defined` and exits unsuccessfully.

### Growing a pool

To add capacity to an existing pool at runtime without restarting the API server:

```bash
nico-admin-cli resource-pool grow -f <toml-file>
```

The argument to `-f` is the path to a TOML file containing additional values. Its tables use top-level pool names, without the seed file's `pools` table.

#### Constraints

- Growth adds only missing Integrated values and cannot remove or change existing entries. Repeated values preserve their original assignment mode.
- An all-Integrated batch is atomic and can create a new Integrated pool.
- Remote growth accepts one existing remote pool at a time and preserves its saved binding. Growth files do not accept backend selectors.

Refer to [Grow a Pool](../../configuration/resource-pool-backends.md#grow-a-pool) for remote replay and pending-definition conflicts.

#### Example

To add a range of 500 VNIs to the internal VPC pool, create a TOML file containing the new range:

```toml
[vpc-vni]
type = "integer"
ranges = [{ start = "2025500", end = "2026000" }]
```

Then run:

```bash
nico-admin-cli resource-pool grow -f grow-vpc-vni.toml
```

For an Integrated pool, the server inserts any missing values from 2025500 through 2025999 into `vpc-vni`. Already present values and the previously defined range (2024500–2025499) are unchanged.

After growing an Integrated pool, run `nico-admin-cli resource-pool list` to confirm its new size. For a Postgres pool, growth extends eligibility. New capacity depends on the installed inventory. The provider supplies no capacity counts.

> **Network team coordination required.** Before growing a VNI pool, confirm with the network
> team that the new VNI range is covered by their route-target import and export policies. VNI
> values that fall outside the network's configured policy range will result in VPCs that have no
> external connectivity even though they are created successfully by the API.

---

## Relationship to routing profiles

The routing profile assigned to a VPC determines which pool its VNI is drawn from. Specifically,
the `internal` field of the resolved routing profile controls pool selection.

- If `internal = true`, the VNI is allocated from `vpc-vni`.
- If `internal = false`, the VNI is allocated from `external-vpc-vni`.

This means that the VNI pool ranges implicitly define the route-target range for each profile
class. Internal VPCs will have native route-targets in the form `<asn>:<value-from-vpc-vni>`.
External VPCs will have native route-targets in the form
`<asn>:<value-from-external-vpc-vni>`. The network team must configure their EVPN policies
accordingly.

For supported FNN VPCs, [Changing a VPC Routing Profile](changing_vpc_routing_profiles.md) updates the active profile and VNI without deleting the VPC. The old VNI remains allocated until the operator verifies every affected consumer and explicitly releases it. Retention permits conditional reuse of that VNI; it does not guarantee that a reverse change passes current authorization and configuration checks.

For full details on how routing profiles are configured and resolved, see
`docs/manuals/vpc/vpc_routing_profiles.md`.

### Simplifying network team coordination

A VPC's native route-target (`<datacenter_asn>:<vpc_vni>`) is unique per VPC. Network devices
that need to import routes from multiple VPCs must either track each VNI individually or import a
covering aggregate. Either approach requires ongoing coordination as VPCs are created and
destroyed.

`route_targets_on_exports` in the routing profile avoids this. Route-targets listed there are
applied to every route the VPC advertises, in addition to the native VNI-based tag. Because all
VPCs sharing the same routing profile carry the same additional export tags, the network team can
configure a single import policy that covers all VPCs in that profile class — regardless of how
many VPCs exist or what their individual VNIs are. When a new VPC is created under the same
profile, its routes are immediately visible to the existing network policy without any
reconfiguration.

A conventional deployment adds a shared export tag to the `INTERNAL` profile (for example,
`{ asn = <datacenter_asn>, vni = 50200 }`) and configures network devices to import `:50200`.
All internal VPC routes then become reachable from the fabric under that single import, without
tracking individual VNIs.

See [VPC Routing Profiles](vpc_routing_profiles.md) for the `route_targets_on_exports` field
reference.

---

## Troubleshooting

### VPC creation fails with a resource-exhausted error

The selected pool has no eligible automatic VNI available. The VNI pool selected depends on the
routing profile of the VPC being created.

1. Run `nico-admin-cli resource-pool list` and check `Status`. For `Known` counts, `Used` equal to `Size` confirms there are no free values, including when both are zero. A lower `Used` count does not rule out automatic allocation exhaustion: the remaining values may be manual-only. Check that the range being grown allows automatic allocation (`auto_assign = true`, the default).
1. Coordinate a new range with the network team. For a Postgres pool, check that the range includes available VNIs in the installed provider inventory.
1. Run `nico-admin-cli resource-pool grow -f <file>` with the new range.
1. Retry the VPC creation.

If the pool appears to have free capacity but creation is still failing, verify that the routing
profile is being resolved as expected. If the VPC's routing profile resolves to `internal = false`
but only the `vpc-vni` pool was grown, the growth will not help.

### The external-vpc-vni pool is missing or full at startup

The `external-vpc-vni` pool is optional. Its absence or exhaustion does not by itself block startup, but creation of an external VPC requires an eligible free value.

If the pool has never been seeded, add its definition to the initial-objects file and restart, or create an Integrated pool through `nico-admin-cli resource-pool grow -f <file>`. If the pool already exists but is full, use explicit growth or release an allocation through its normal lifecycle. Editing its seed declaration and restarting does not add capacity.

### Pool size appears smaller than expected after a config change

Editing an existing seed definition does not grow or shrink its inventory. Use explicit growth for additional values. For an Integrated pool, confirm the effective size with `nico-admin-cli resource-pool list`. For a Postgres pool, check that the installed inventory and Core eligibility cover the requested values.
