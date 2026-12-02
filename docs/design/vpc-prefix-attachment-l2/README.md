# VpcPrefix `attachment` L2|L3 (FNN mix-mode)

- **Status:** Implementation in progress (locked product decisions below)
- **Upstream:** [#9876](https://github.com/dsx-ai-factory/infra-controller/issues/9876)
- **Audience:** REST, Core IPAM/segment, DHCP, DPU agent
- **Related docs:** [Network isolation](../../manuals/network_isolation.md),
  [VPC network virtualization](../../manuals/vpc/vpc_network_virtualization.md),
  glossary FNN

## Problem

VM-based deployments need **mix mode** on an FNN VPC:

- Multiple **VF** interfaces on guest VMs share one **VLAN ↔ L2VNI** domain.
- **PF** (DPU↔ToR) stays on **L3 VNI** / type-5 EVPN (today’s FNN linknet path).

Today every `vpcPrefixId` attach creates a **new** non-stretch Tenant segment
(`can_stretch=false`, no VLAN/VNI) via
`PrefixAllocator::allocate_network_segment_for_prefix`
(`crates/api-core/src/network_segment/allocate.rs`). REST `VpcPrefix` is IPAM-only
(no attachment / L2 knobs). REST Subnet create is ETV-only, so tenants cannot
open FNN L2 through Subnet.

Site `UNIQUE(vlan_id)` on `network_segments` means two segments cannot share a
VLAN. Sharing a VLAN across VFs therefore requires **one** stretchable segment.
Core also rejects multiple Instance interfaces with the same
`network_segment_id` because DHCP CircuitId resolution historically keyed L2
interfaces by VLAN (`vlan{id}`), which collides when two IFs share a segment
(`crates/api-model/src/instance/config/network.rs`,
`crates/rpc-utils/src/dhcp.rs`).

## Locked decisions

| Topic | Decision |
| --- | --- |
| Field shape | Enum `attachment: L2 \| L3` on VpcPrefix (create + read) |
| Default | `L3` (preserves today’s linknet behavior) |
| When L2 segment is created | **At VpcPrefix create** (not first attach) |
| DHCP | **Strategy B**: one L2 segment / VLAN / L2VNI; **per-interface DHCP identity** |
| v1 topology | **PF + VF(s) on the same Instance** required |

## Non-goals (v1)

- Caller-supplied VLAN or L2VNI (keep site pool allocation).
- Opening FNN Subnet on REST.
- Updating `attachment` after create.
- Changing ETV Subnet / Flat behavior.
- Inventory PATCH races unrelated to prefix/segment lifecycle (#9869 class).

## Target model

```text
FNN VPC
├── VpcPrefix A  attachment=L3  → per-IF linknet segments (vlan/vni none)
└── VpcPrefix B  attachment=L2  → one stretchable segment S (vlan V, l2vni W, SVI)
        │
Instance
├── PF  → vpcPrefixId=A  → is_l2_segment=false, l3_vni=vpc_vni (DPU↔ToR)
└── VF0..N → vpcPrefixId=B → share S; same vlan/vni; distinct IPs + CircuitIds
```

`attachment=L2` is how REST circumvents per-VF VLAN uniqueness: VFs never
allocate their own VLAN; they join the prefix’s single L2 segment created at
prefix create.

## API contract

### OpenAPI / REST

- New enum `VpcPrefixAttachment`: `L2` | `L3`.
- `VpcPrefixCreateRequest.attachment`: optional; omit ⇒ `L3`.
- `VpcPrefix` response includes `attachment` (always present; no `omitempty`).
- `attachment` is **immutable** after create (`UpdateRequest` does not accept it).
- Validation:
  - `L2` only when owning VPC `networkVirtualizationType=FNN`.
  - Prefix length must admit multi-host L2 + SVI (reject sizes that Tenant
    stretchable create already rejects, e.g. too-narrow prefixes).
- Instance attach rules unchanged at the selector level: FNN still uses
  `vpcPrefixId` / `vpcId` (not `subnetId`). L2 vs L3 is entirely a property of
  the selected prefix.

### Fern / operator docs

- Changelog entry for `attachment`.
- Update network-isolation / virtualization docs: FNN may expose a **prefix-
  scoped** tenant L2 domain when `attachment=L2` (today’s isolation manual
  states NICo does not stretch tenant L2 — that claim must be revised for this
  feature).

## Persistence

New columns on `vpc_prefix` (Core DB; REST mirrors status as today):

| Column | Type | Notes |
| --- | --- | --- |
| `attachment` | enum/`text` constrained to `L2`/`L3` | `NOT NULL`, default `L3` |
| `l2_network_segment_id` | nullable UUID FK → `network_segments` | set only when `attachment=L2` |

Migration follows repo rules: additive, no `IF NOT EXISTS`, live-writer safe;
default `L3` for existing rows.

## Create-time L2 path

When `CreateVpcPrefix` runs with `attachment=L2` on an FNN VPC:

1. Create the IPAM prefix row as today.
2. In the same Core transaction (or equivalent atomic workflow):
   - Create a **stretchable** Tenant network segment for that VPC
     (`can_stretch=true`).
   - Pool-allocate **VLAN + L2VNI** (existing `CreateNetworkSegment` / save
     path — not `allocate_network_segment_for_prefix`).
   - FNN + stretch ⇒ SVI via existing `allocates_svi_for` / `get_svi_ip`.
   - Persist segment to Ready (or the controller state that stretchable
     segments already use — must be attachable before first Instance create).
3. Store `l2_network_segment_id` on the prefix.
4. On any failure after partial work: fail the prefix create; do not leave an
   orphan L2 prefix without a segment (or clean up segment before returning).

`attachment=L3` create is unchanged (no segment at create; per-IF linknets on
attach).

### Delete / release

- Reject delete of an `L2` prefix while any Instance interface still references
  it.
- After last detach: delete/release the stretchable segment so VLAN/VNI return
  to the pool (same release path as other Tenant segments).

## Attach / IPAM

| Prefix `attachment` | On interface allocate |
| --- | --- |
| `L3` | Today: `allocate_network_segment_for_prefix` → new linknet per IF |
| `L2` | Reuse `vpc_prefix.l2_network_segment_id`; allocate host IP(s) from the shared prefix into that segment; **do not** create a new linknet |

Dual-stack: one shared L2 segment; both address families attach to it (mirror
existing Create-then-Attach for dual-stack, but against the shared segment).

Auto `vpcId` selection that resolves to an `L2` prefix must use the same reuse
path (selection may need to prefer or require an explicit `vpcPrefixId` for L2
in v1 — call out in implementation if auto-select is ambiguous).

## DHCP strategy B

### Today

In `HostConfig::try_from` (`crates/rpc-utils/src/dhcp.rs`):

- FNN **and** `!is_l2_segment` (or non-DPU-OS): CircuitId = **port name**
  (`pf0hpf…` / `pf0vfN…`).
- Else (L2): CircuitId = `vlan{vlan_id}`.

Two interfaces on the same VLAN therefore share one map key and overwrite each
other. Core validate forbids duplicate `network_segment_id` for the same reason.

### B (v1)

Keep **one** stretchable segment (one VLAN, one L2VNI, one SVI). Give each
interface a **distinct DHCP identity**:

1. For FNN interfaces with `is_l2_segment=true` that participate in a shared
   L2-attachment domain, build CircuitId from **port identity** (same scheme as
   FNN L3: PF / `pf0vf{id}`), **not** `vlan{id}`.
2. Prefer deriving CircuitId from function type + VF id in v1 (no new proto
   field required). An explicit `dhcp_circuit_id` on the wire is a follow-up if
   derivation proves insufficient.
3. Relax `InstanceNetworkConfig` “one interface per `network_segment_id`”
   **only** when every colliding interface resolves to a prefix with
   `attachment=L2` (or equivalently when the shared segment is the
   prefix-owned L2 segment). Keep the existing reject for L3 linknets and ETV.
4. Confirm dhcp-server / dhcp cache continue to key leases on
   `(mac, …, circuit_id, …)` so distinct CircuitIds yield distinct leases on
   the shared VLAN.

Data plane remains shared L2; only the DHCP control-plane key is per-IF.

## Agent / fabric

Existing agent branch on `is_l2_segment` already programs VLAN+L2VNI vs VPC L3
VNI (`ethernet_virtualization.rs`). v1 requires:

- Same host: PF L3 + multiple VFs on shared L2.
- DHCP host config: **N** CircuitId entries for N VFs (no single `vlan*`
  overwrite).
- Lab: ToR carries L2VNI for the shared VLAN and L3VNI for the VPC.

## v1 acceptance criteria

1. Create FNN VPC; create prefix A (`L3`) and prefix B (`L2`); B reports a
   Ready L2 segment with allocated vlan/vni; A has null `l2_network_segment_id`.
2. Create Instance with PF→A and at least two VFs→B (same `vpcPrefixId`).
3. Core: PF has its own L3 linknet segment; VFs share B’s segment; distinct
   host IPs; config validate succeeds.
4. Agent flat config: PF `is_l2_segment=false`; VFs `is_l2_segment=true` with
   identical vlan/vni; DHCP map has distinct CircuitIds per VF.
5. Lab smoke: VMs on VF0/VF1 L2-reachable on the shared VLAN; PF path uses L3
   VNI toward ToR.

## Implementation phases

| Phase | Deliverable | Unblocks |
| --- | --- | --- |
| **0** | This design (locked) | Review |
| **1** | OpenAPI + SDK + DB + Core create-time stretchable segment for `attachment=L2` | L2 domain exists |
| **2** | Attach reuses `l2_network_segment_id` + shared IPAM (single VF) | First VF on L2 |
| **3** | DHCP CircuitId B + validate exception for shared L2 | Multi-VF |
| **4** | PF(L3)+multi-VF(L2) Core/agent tests, lab E2E, doc updates | Ship |

## Risks

- **Doc vs product:** isolation manuals deny tenant L2 stretch; Core already
  supports FNN L2 via gRPC — REST+docs must align when shipping.
- **Prefix capacity:** one L2 domain must hold all VF host addresses + SVI.
- **Lifecycle:** VLAN/VNI leak if prefix delete and segment release diverge.
- **Auto `vpcId` → L2 prefix:** selection among multiple L2 prefixes needs an
  explicit rule in Phase 2.
- **Blast radius:** shared L2 across VFs is intentional; document tenant
  isolation difference vs per-VF L3 linknets.

## Extension points (code)

| Concern | Location |
| --- | --- |
| REST schema / handlers | `rest-api/openapi/spec.yaml`, `api/pkg/api/model/vpcprefix.go`, `handler/vpcprefix.go` |
| Core prefix create | `crates/api-core` vpc_prefix handlers + workflow |
| L3 linknet factory (do not reuse for L2) | `network_segment/allocate.rs` `allocate_network_segment_for_prefix` |
| Stretchable create / VLAN pool | `handlers/network_segment.rs` save / allocate_vlan_id |
| Attach branch | `crates/api-core/src/instance/mod.rs` + PrefixAllocator |
| Multi-IF validate | `crates/api-model/.../network.rs` |
| DHCP CircuitId | `crates/rpc-utils/src/dhcp.rs` `HostConfig::try_from` |
| Agent L2/L3 render | `crates/agent/src/ethernet_virtualization.rs` |
