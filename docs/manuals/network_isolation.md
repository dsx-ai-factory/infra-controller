# Network Isolation

Tenant network isolation spans three independent fabrics. Each
fabric uses a different mechanism, is configured through a different operator
API, and is verified separately. This page summarises the model so an operator
can choose the right guide; it is not a replacement for the per-fabric
configuration guides linked below.

| Fabric | Operator-facing primitive | Isolation enforced by |
|:-------|:--------------------------|:----------------------|
| Ethernet | VPC + VpcPrefix (+ optional Network Security Group) | FNN routed overlay (`attachment=L3` type-5 EVPN by default; optional `attachment=L2` shared VLAN/L2VNI), ETV Layer 2 overlay, or operator-managed Flat fabric |
| InfiniBand | InfiniBand partition | UFM P_Key partition membership; `IbFabricMonitor` reconciler |
| NVLink | NVLink logical partition | NMX-C partition lifecycle; `NvlPartitionMonitor` reconciler |

---

## Who configures what, and how

Network operations split across two roles. The per-fabric guides tag every
operation with its role and interface using the model below; read this once,
then use the operations matrix in each guide.

**Operator** (site administrator)

- Day-0 site setup is **TOML** in the API server configuration. After Day 0,
  TOML changes are rare.
- For Day-1+ operations, prefer the **REST API**, or **`nicocli`** (its CLI
  wrapper).
- Use **`nico-admin-cli`** (which speaks the gRPC API directly) only for
  operations the REST API does not expose — for example, NMX-C endpoint
  registration or break-glass fabric cleanup.

**Tenant**

- Never edits TOML.
- Uses the **REST API** or **`nicocli`** exclusively.
- If neither exposes a required operation, that is a gap: **file a bug**
  against the REST API / `nicocli` rather than reaching for `nico-admin-cli`.

REST paths in the matrices are shown against the `/v2/org/{org}/nico/...`
placeholder; `nicocli` commands follow the `nicocli <resource> <verb>` form.
See the **REST API Reference** tab and the
[nicocli Reference](nicocli-reference.md) for exact request bodies and flags.

---

## Ethernet

**Operations**

| Task | Role | Interface |
|---|---|---|
| IP / VNI / ASN pools, `datacenter_asn`, routing profiles, `deny_prefixes`, admin network | Operator | **TOML** — Day 0 / rare. See the VPC manuals below. |
| Create / update / delete a VPC | Tenant | **REST** `…/nico/vpc` · `nicocli vpc create` |
| Create / update / delete a VpcPrefix | Tenant | **REST** `…/nico/vpc-prefix` · `nicocli vpc-prefix create` |
| Establish VPC peering | Tenant | **REST** `…/nico/vpc-peering` · `nicocli vpc-peering create` |
| Attach a Network Security Group to a VPC or instance | Tenant | **REST** (`update-vpc` / `update-instance`) · `nicocli` |

See [Who configures what, and how](#who-configures-what-and-how) for the role
and interface model.

On routed FNN interfaces (`attachment=L3`, the default), an instance draws
addresses from one of the **VpcPrefixes** attached to the VPC. For IPv4, NICo
carves a /31 link-net per interface from the prefix — one address to the
instance, one to the DPU's routed port in the VPC's VRF. An instance may
participate in several VPCs at once by having interfaces drawing from
prefixes in different VPCs. On the DPU of the managed host backing the
instance, each related VPC materialises as a Linux VRF; every host interface
drawing from a prefix in that VPC lives in that VRF. DPUs advertise these
host routes as EVPN type-5 (IP-prefix) routes.

For FNN VM mix-mode, a VpcPrefix may instead use `attachment=L2`. At prefix
create, NICo provisions one stretchable Tenant segment (VLAN and L2VNI, with
SVI) for that prefix. Multiple Instance VFs that select the same L2 prefix
share that L2 domain; other interfaces on the same Instance can still use L3
prefixes for DPU↔ToR type-5 EVPN. DHCP on shared L2 uses per-port CircuitIds
so leases stay distinct. Caller-supplied VLAN/VNI and FNN Subnet REST remain
out of scope; see
[VpcPrefix attachment L2|L3](../design/vpc-prefix-attachment-l2/README.md)
and [#9876](https://github.com/dsx-ai-factory/infra-controller/issues/9876).

ETV separates tenant segments into Layer 2 broadcast domains. The DPU assigns
the host port to the segment's VLAN and maps the VLAN to its Layer 2 VNI when
one is configured. With Flat networking, the host attaches directly to a
`HostInband` segment. The operator controls isolation on the physical or SDN
fabric. See [Flat VPCs and Zero-DPU Hosts](vpc/flat_vpcs_zero_dpu.md).

FNN Ethernet isolation has three layers:

- **Routing isolation (VPC / VRF).** VRFs are isolated by default. A route
  advertised in one VPC does not appear in another VPC's VRF. Cross-VPC
  reachability is opt-in via VPC peering or controlled route leaking on the
  VPC's routing profile.
- **Default isolation (admin overlay).** A managed host never carries tenant
  traffic unless a tenant configuration places it in a VPC. During normal release,
  only the primary DPU configures a host-facing admin port.
- **L3 / L4 filtering (Network Security Groups).** Stateful or stateless
  rule-based filtering within or across VPCs, attached at VPC or instance
  scope.

The Ethernet configuration model is documented in the VPC manuals; this
overview does not duplicate them:

- [VPC Network Virtualization](vpc/vpc_network_virtualization.md) — the full
  VXLAN / EVPN, VRF, BGP, routing-profile, and DPU-config reference, including
  [Default Isolation: The Admin Overlay](vpc/vpc_network_virtualization.md#default-isolation-the-admin-overlay)
- [VPC Routing Profiles](vpc/vpc_routing_profiles.md) — route-target imports /
  exports and controlled route leaking
- [VPC Peering](vpc/vpc_peering_management.md) — opt-in cross-VPC reachability
- [Network Security Groups](networking/network_security_groups.md) — L3 / L4
  rule filtering and site-wide operator overrides
- [Flat VPCs and Zero-DPU Hosts](vpc/flat_vpcs_zero_dpu.md) — the
  operator-managed data plane for hosts without a NICo-managed DPU

---

## InfiniBand

Each tenant InfiniBand partition maps to a UFM P_Key. Membership is enforced
by the subnet manager at the fabric level: hosts that are not members of a
P_Key cannot exchange traffic with other members of that P_Key, regardless
of physical connectivity. NICo reconciles desired partition membership against
UFM via the `IbFabricMonitor` background task and surfaces the synchronisation
status to operators and to tenants.

See [Configuring InfiniBand Partitions](networking/infiniband_partitioning.md)
for the operator configuration guide, and the
[InfiniBand Setup Runbook](../playbooks/ib_runbook.md) for the prerequisite
UFM / OpenSM hardening.

---

## NVLink

NVLink logical partitions express how GPUs should be grouped across hosts.
Within each physical NVLink domain, NICo places the requested GPUs into an
NMX-C partition and reconciles that partition through the NMX-C gRPC API.
Multiple tenants' partitions can coexist in one physical domain, while GPUs in
different partitions remain isolated from each other.

See [NVLink Partitioning](nvlink_partitioning.md) for the operator
configuration guide.

---

## Cross-cutting behaviour

The following invariants apply to every fabric.

- **Per-fabric synchronisation status.** Each instance's `InstanceStatus`
  exposes a per-fabric `configs_synced` field that is `true` only when the
  observed fabric state matches the desired configuration.
  The aggregate `configs_synced` field is the logical AND of all per-fabric fields, the extension services `configs_synced` field, and the instance configuration acknowledgement from the DPU agents, and gates the instance's `Ready` state. Refer to [`Fmds`](../architecture/health/health_probe_ids.md#fmds) for the acknowledgement.
- **Provisioning blocks on isolation convergence.** During initial
  provisioning, the instance state machine waits until every requested fabric
  has applied the desired configuration before the instance is marked `Ready`.
  Tenants observe this as the `Configuring` tenant state, and the machine
  remains in `WaitingForNetworkConfig` until the DPU reports back.
- **Normal release waits for DPU confirmation.** The controller waits for the
  managed DPUs to report the desired configuration version before deleting the instance record.
  This is not confirmation from every fabric; refer to
  [network cleanup](../operations/tenant-lifecycle-cleanup.md#network-cleanup-between-tenants).
- **Force deletion waits for retained Service VPC interface cleanup by default.** Unless Service VPC interfaces remain or a force-delete request saved a `--wait-for-instance-dpu` wait, force deletion does not wait for DPU acknowledgement. It requests external fabric cleanup, including InfiniBand port unbinding. Deleting records does not independently confirm that a DPU has stopped forwarding tenant traffic. The [Force Delete playbook](../playbooks/force_delete.md#default-service-vpc-cleanup) describes default Service VPC interface cleanup, the explicit orphan override, and the separate optional Admin-network wait.
- **External fabric reachability is monitored.** Each external fabric service
  (UFM and NMX-C) is monitored from NICo with request-success and latency
  metrics so that fabric-side outages can be distinguished from NICo-side
  configuration errors.

For the architectural rationale and the patterns shared across all three
fabrics, see
[Networking Integrations](../architecture/networking_integrations.md).

For the Day 0 IP, DHCP, DNS, and admin-network configuration that every
isolation guarantee on this page rests on, see
[IP and Network Configuration](../provisioning/ip-and-network-configuration.md).
