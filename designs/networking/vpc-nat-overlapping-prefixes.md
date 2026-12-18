# NAT When VPCs With Overlapping Prefixes Share a DPU

## Software Design Document

Revision history: 0.1 (2026-12-17), first draft.

Statements about current behavior describe `main` at commit `836080a9b77a04cf38c7f81323833c8dfce6a244`.

Requirement: follows from [#10319](https://github.com/dsx-ai-factory/infra-controller/issues/10319), split out of [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988). This document amends the public IP design and the load-balancer design (section 6 lists the sections it changes).

## Summary

- HBN's translation rules are not VRF-aware, and every VRF on a DPU shares one connection-tracking zone. Port translation is the only edge function that keeps state there, so it is the only one that breaks when two VPCs on one DPU use the same private addresses. One-to-one public IPs and load-balancer listeners are stateless and bound to a per-VPC sub-interface, so this design expects them to keep working (check N1).
- On a tenant host's DPU the unsafe case cannot be built today. Core already refuses an instance whose VPCs overlap, with or without the tenant prefix overlap gate. This design makes the edge services depend on that rule explicitly and adds the checks the rule does not cover.
- The place with no existing check is the edge pair of the shared NAT gateway. It serves many VPCs by definition and has no instance. v1 refuses a gateway on a pair that already serves an overlapping VPC, at the API, at render time and at startup.
- The fix is one connection-tracking zone per VRF in HBN. It removes the collision on every DPU, and OVS can limit each zone, so it also gives the per-VPC session cap. This design assumes HBN's configuration cannot express a zone per VRF today (open question 1). It states what NICo needs from HBN and keeps the guard rails until a DPU reports it.
- If HBN cannot provide zones per VRF, the fallback for the gateway translates twice: a stateless one-to-one rule on each host's own DPU maps the instance to a site-unique intermediate address, and the edge pair port-translates addresses that no longer overlap. It uses only rules HBN has today, subject to open question 3, and costs a second leaf VRF and an address pool.
- Until zones exist, a per-VPC session cap cannot be enforced on a shared table. v1 reports table use per DPU and bounds who shares an edge pair.
- The service endpoint design uses stateless rules only, so overlapping consumers and providers need no guard there (section 3.7).

## 1. Introduction

The public IP design puts translation on the DPU in front of each host, and the load-balancer design adds an optional shared NAT gateway on a pair of edge hosts. Both state one constraint in a sentence: the VPCs that translate on one DPU need prefixes that don't overlap. Neither says which functions fail, how they fail, what happens to the connection table when one tenant fills it, or how the constraint is ever lifted.

NICo also lets VPCs reuse a prefix. With `tenant_prefix_overlap_enabled`, two FNN VPCs can hold the same tenant-managed `VpcPrefix` when their routing keeps them isolated. A site that turns this on will have many VPCs on `10.0.0.0/16`, and the first tenant who asks for a shared egress address for two of them meets the constraint.

This document settles the constraint. It lists the failure cases, states the checks precisely and where they run, chooses the fix, and defines session limits.

### 1.1 Purpose

1. A matrix of which edge function is safe when two VPCs on one DPU overlap.
2. The v1 guard rails in Core, as exact checks with their call sites.
3. The fix, with the alternatives compared and the questions each one raises for HBN and DPF maintainers.
4. Session limits: a per-VPC cap, where it is enforced and what a tenant sees.
5. How a site moves from the guard rails to the fix.

### 1.2 Definitions

- **Overlap.** Two VPCs overlap when any retained prefix of one contains, or is contained by, any retained prefix of the other, in the same address family. This is the test `prefixes_overlap_across_vpcs` applies in `crates/api-core/src/handlers/tenant_prefix_overlap.rs`. Retained prefixes include ones being deleted.
- **VPCs on a DPU.** Every VPC that has a VRF on the DPU: the VPCs of the instance's physical and virtual function interfaces in its current, previous and pending network configuration, the VPCs of its active or terminating service-VPC interfaces, and, on an edge DPU, every VPC with a gateway there.
- **Port translation.** Source translation with a port range: the `sourceTranslation` binding kind, per-host egress, and the shared NAT gateway. It is the only stateful translation in these designs.
- **Stateless translation.** One-to-one bindings, listener bindings with their reply rules, and the rules of the service endpoint design.
- **Zone.** An OVS connection-tracking zone. Entries in different zones never match each other.
- **Translating DPU.** A DPU with one or more port-translation rules in its network config.

### 1.3 Scope

In scope: IPv4, FNN VPCs, DPUs running HBN, the bindings of the public IP design, the listener bindings and shared NAT gateway of the load-balancer design, and how the rules of the service endpoint design relate to the shared zone.

Out of scope: BF4 Astra, which does not run HBN. IPv6, which these designs do not translate. Changing the instance admission rule that keeps overlapping VPCs off one instance (section 3.2). Session synchronization between the two edges of a pair.

#### 1.3.1 What This Design Takes as Given About HBN

Stated as facts:

- HBN NAT rules are not VRF-aware.
- Port translation uses connection tracking in OVS, in one zone shared by every VRF on the DPU.
- One-to-one static NAT is stateless and is bound to a sub-interface.
- Listener rules are stateless and match L4 ports.
- The connection-tracking table is one table per DPU with one limit. When it is full, new flows are dropped without any signal to the sender. There is no per-VRF cap.
- OVS supports a limit per zone, set with `ovs-appctl dpctl/ct-set-limits zone=N,limit=M`. With one zone for all VRFs, a per-VRF limit cannot be expressed.

Assumed, each with the question or check that settles it:

- NVUE has no zone setting per VRF, per interface or per rule (open question 1).
- One-to-one and listener rules take no entry in the shared zone, also while port translation is active on the same DPU, as long as each VPC has its own sub-interface toward the leaf (check N1).
- When the table is full, existing flows continue and nothing leaves untranslated (check N6).
- Entries of stateful security groups count against the same table (open question 5).

#### 1.3.2 What This Design Takes as Given About NICo

- The FNN template (`crates/agent/templates/nvue_startup_fnn.conf`) renders one VRF per VPC on a DPU, named `vpc_<vni>`. It renders no sub-interface of an uplink, no NAT rule and no NAT system setting today. Those arrive with the public IP design.
- The agent already renders connection-tracking state for one feature: stateful security groups, through `system reflexive-acl` and `conntrack` matches, when `stateful_acls_enabled` is set.
- An instance has one machine. A DPU serves more than one VPC when its instance has interfaces in several VPCs, for example the physical function in one and a virtual function in another, or when a service-VPC interface is attached.
- `validate_instance_network` refuses an instance whose VPCs, together with their direct peer imports, overlap. It runs on allocation and on network changes, holds the `tenant_prefix_overlap` lock, and applies whether `tenant_prefix_overlap_enabled` is on or off. `validate_retained_host` repeats the check when Core builds a DPU's network config and at startup, with the gate on, or with it off when a tenant-managed prefix is duplicated.
- Two `VpcPrefix` records can overlap only as identical CIDRs under tenant-managed site prefixes, and only when both VPCs use a routing profile with `tenant_prefix_overlap_eligible`, `internal = true`, no route-target imports or exports, no leaks and no anycast prefixes. Operator-managed and rootless prefixes that already overlap are tolerated as legacy.
- Service-VPC slots require `tenant_prefix_overlap_enabled = false`.
- With the gate on, `validate_retained_host` also requires every FNN VPC of every instance on a DPU-managed host to resolve to an isolated profile: internal, with no route-target imports or exports, no leaks and no anycast prefixes. Prefix reuse is therefore a property of the site. A site that enables it gives no VPC a leaked default or a route-target import, and the internet link of the public IP design is the north-south path for every VPC there.
- NICo's DPF flavors chain the physical ports `p0` and `p1` directly to HBN's `p0_if` and `p1_if` and mark them with `hbn_uplink`. The only services NICo deploys on a BF3 are HBN, the DHCP server, FMDS, the agent and telemetry. Tenant extension services attach behind HBN through service-VPC slots.

## 2. System Architecture

### 2.1 What Breaks

The running example of the sibling designs has tenant `acme` with VPC `prod`, `10.20.0.0/16`, VNI 2024501. Add a second VPC, `batch`, VNI 2024507, that reuses `10.20.0.0/16` under the tenant prefix overlap rules. Both ask for a shared NAT gateway, and both gateways land on the same edge pair.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 240}}}%%
flowchart TB
    a["prod: db-1<br/>10.20.1.20:40000<br/>to 198.51.100.7:443"]
    b["batch: job-1<br/>10.20.1.20:40000<br/>to 198.51.100.7:443"]
    subgraph edge["Edge DPU"]
        va["VRF vpc_2024501<br/>rule: translate to<br/>203.0.113.50"]
        vb["VRF vpc_2024507<br/>rule: translate to<br/>203.0.113.51"]
        ct["One connection-tracking<br/>zone, one entry<br/>for this 5-tuple"]
        va --> ct
        vb --> ct
    end
    leaf["Leaf internet VRF"]
    a --> va
    b --> vb
    ct -->|"both flows leave<br/>as 203.0.113.50"| leaf
    leaf -.->|"reply reaches one<br/>VPC, or neither"| ct
```

The two flows have the same protocol, addresses and ports. The shared zone holds one entry for that 5-tuple, so batch's first packet matches the entry that prod's flow created and takes prod's translation. Three outcomes are possible, and each breaks the isolation between the two VPCs:

1. batch's traffic leaves with prod's gateway address.
2. The reply is delivered to the VPC that owns the entry. prod's host receives a reply to a connection it did not open, and batch's connection times out.
3. The reply matches nothing usable and is dropped.

A collision needs equal addresses and ports in both VPCs. Tenants choose both, so isolation cannot rest on how often they match. Keeping the flows of two VPCs apart is a requirement on the gateway for any addresses and ports their hosts use. Stating the constraint in documentation does not meet that requirement, so Core refuses the configuration in v1.

The same reasoning applies to one host's DPU if its instance had interfaces in two overlapping VPCs with port translation in either.

### 2.2 The Matrix

Two VPCs on one DPU overlap. Which function still works:

| Function | State kept in the shared zone | Result | Condition or reason |
|---|---|---|---|
| One-to-one public IP | None | Safe, with a condition | Each VPC has its own sub-interface toward the leaf, which the internet link gives it. To confirm: that one-to-one flows take no connection-tracking entry once port translation on the same DPU puts HBN in dynamic mode (check V4 of the public IP design). Until confirmed, the condition is "no port translation on the same DPU". |
| Load-balancer listener and reply rules | None | Safe, with the same condition | The rules match the public address and L4 ports on the VPC's own sub-interface. Health checks run inside the VPC's VRF and are not affected. |
| Per-DPU port translation (`sourceTranslation`, `PerHost` egress) | One entry per flow | Unsafe | Two VPCs with the same instance address produce the same 5-tuple. Cannot arise from instance interfaces today (section 3.2). |
| Shared NAT gateway on an edge pair | One entry per flow, for every gateway on the pair | Unsafe | The pair serves many VPCs by definition. Each VPC having its own sub-interface and its own public address does not help, because the shared zone holds one entry for a 5-tuple whichever VRF the packet is in. |
| Service-endpoint rules: a one-to-one pair on the consumer's DPU, listener and reply rules on the backend's DPU | None | Safe, with the same condition | Each VPC's rules sit on its own service link sub-interface. The service endpoint design uses no port translation (section 3.7). |
| Port translation for endpoints on a DPU that serves several consumer VPCs. Not used by the service endpoint design. | One entry per flow | Unsafe | Consumers of one service overlap as a matter of course, so this case cannot be handled by refusing it (section 3.7). |

Two things next to NAT are affected by the table and its limit:

- **Stateful security groups.** This design assumes their entries count against the same table. Whether they also use the same zone as translation is open question 5. If they do, a reply in one VRF could match an `established` entry that another VRF created. Instance admission keeps overlapping VPCs off a host's DPU, so this has no path today.
- **Flows of a host that fills the table.** Section 3.6.

### 2.3 Where the Problem Lives

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 250}}}%%
flowchart TB
    subgraph host["A tenant host's DPU"]
        h1["VPCs: those of<br/>one instance.<br/>Overlap refused by<br/>instance admission"]
        h2["Port translation:<br/>that host's<br/>addresses only"]
    end
    subgraph edge["An edge DPU"]
        e1["VPCs: every VPC with<br/>a gateway on the pair.<br/>No instance, so no<br/>existing check"]
        e2["Port translation:<br/>every host of<br/>every such VPC"]
    end
    subgraph ep["A DPU with service links"]
        s1["VPCs: consumers and<br/>providers of services.<br/>Overlap is the<br/>normal case"]
        s2["Stateless rules only,<br/>nothing in the<br/>shared zone"]
    end
    host ~~~ edge
    edge ~~~ ep
```

The host's DPU is protected by a rule that already exists for another reason. The edge DPU has no check, and v1 adds them there. Refusing overlap on service links would refuse the feature, so the service endpoint design keeps every rule stateless and needs no check (section 3.7).

## 3. Detailed Design

### 3.1 Guard Rails in Core

All checks below use the overlap test of section 1.2 on retained prefixes, loaded with `db::vpc_peering::get_retained_prefixes_by_vpcs`. Every writer takes `db::tenant_prefix_overlap::lock_checks` before any resource lock, as the VPC prefix, peering and instance writers already do, so a prefix and a gateway created at the same moment cannot pass each other. Refusals return `FAILED_PRECONDITION` and name only the caller's own resources, because the conflicting VPC can belong to another tenant. `overlap_error` already follows that rule.

**G1. An instance's VPCs do not overlap.** This is `validate_instance_network`, unchanged. The edge designs now depend on it, so this design adds tests that pin it for the case that matters here: a physical function in one VPC and a virtual function in another VPC with the same prefix is refused with the gate on and with it off.

**G2. Port translation on a host's DPU.** Creating a `sourceTranslation` binding, or setting `internet_egress` to `PER_HOST` on a VPC, is refused for a DPU when any two VPCs on that DPU overlap. G1 already covers the VPCs of tenant interfaces. G2 adds the VPCs of service-VPC interfaces, which G1 does not load. It runs in the binding create handler and in the VPC update handler, for every DPU the change would give a rule.

**G3. A new VPC on a translating DPU.** Adding an interface or a service-VPC attachment to an instance is refused when the DPU is a translating DPU and the new VPC overlaps a VPC already on it. For tenant interfaces this is again G1. The service-VPC attach path gets the new check, next to `validate_service_vpc_tenant_overlap` in `crates/api-core/src/handlers/instance.rs`.

**G4. Gateways on an edge pair.** `CreateNatGateway` for a VPC is refused on an edge pair when the VPC overlaps any VPC that has a gateway on that pair, including gateways being deleted whose edges have not yet reported them gone. When Core chooses the pair, it chooses one without an overlap and refuses with `RESOURCE_EXHAUSTED` if none exists. A provider admin can pin a gateway to a pair, and the same check applies.

**G5. A new prefix.** `CreateVpcPrefix`, and attaching a network segment with a direct prefix to a VPC, are refused when the new prefix would make two VPCs on one translating DPU overlap, or two VPCs with gateways on one edge pair. The check sits in `validate_vpc_prefix_overlaps` in `crates/api-core/src/handlers/vpc_prefix.rs` and in the segment attach path, which already hold the lock.

**G6. Stateless bindings next to port translation.** While the condition in the first two rows of the matrix is unconfirmed, G2 and G3 count a DPU with any binding as a translating DPU when one of its VPCs has port translation. If check N1 shows that stateless rules take no entry in dynamic mode, G2 and G3 narrow to port translation alone and one-to-one and listener bindings are allowed for overlapping VPCs. Rules on service links are not counted (section 3.7).

**G7. At render time.** When Core builds a DPU's network config in `GetManagedHostNetworkConfig`, under the shared `lock_config` lock it already takes, it repeats G2 and G4 for that DPU. If they fail, Core omits every port-translation rule of the DPU from the config and sets the affected bindings or gateways to `Error` with the reason. Traffic that would have been translated has no rule and no path, which fails closed (check N2). This catches state that predates the checks, a replica running older code, and a legacy overlap between operator-managed prefixes, which the retained-host check skips while the gate is off.

**G8. At startup.** Core runs G2 and G4 over all stored bindings and gateways next to the existing `tenant_prefix_overlap` startup validation. That validation blocks startup. G8 lets Core start, marks the objects `Error` and logs them. Blocking the control plane for a datapath fault that G7 already contains would make recovery harder (open question 9).

The checks are conservative in one respect. Two overlapping VPCs collide only when translated instance addresses are equal, and the checks refuse on prefixes. Addresses change with every allocation and a prefix test is stable, so v1 keeps the prefix test (open question 6).

### 3.2 The Host's DPU

G1 means a tenant host's DPU never carries two overlapping VPCs through tenant interfaces. Per-host port translation there only ever sees the addresses of one instance, which are distinct. The constraint in section 1.3.1 of the public IP design is therefore met by an existing rule for every case except service-VPC interfaces, and sites that enable service-VPC slots cannot enable tenant prefix overlap.

This design does not propose relaxing G1. A host with interfaces in two VPCs that share a prefix has two connected routes for one prefix in its own routing table, which is a problem for the host before it is one for the DPU. If a later design relaxes G1, port translation on that DPU needs the fix in section 3.4 first.

One interaction needs a decision. The tenant prefix overlap rules admit a duplicate prefix only for VPCs whose routing cannot connect them: no extra route targets, no leaks, no anycast. An internet link adds a path that is in none of those lists. This design proposes that an internet link does not disqualify a VPC from prefix reuse: its routes never enter EVPN, and its bindings are per-host and either stateless or covered by G1 and G2. The shared NAT gateway does disqualify it in v1, because the gateway's default arrives as an extra route-target import, the same reason the interconnect design gives for attachments (open question 4).

### 3.3 The Edge Pair in v1

With the rule above, a VPC that reuses a prefix cannot have a shared gateway in v1 at all. G4 then matters for legacy overlaps, and it becomes the active check the moment the import rule is relaxed. Until the fix, a site that needs a single egress address for overlapping VPCs has two choices: give each VPC a source-translation binding per host from its own public IPs, which the public IP design supports, or run more edge pairs and let G4 spread the gateways.

The other objects on an edge pair follow the gateway. An edge DPU carries every VPC that holds a slot on it and takes routes from the border and from interconnect peers, and the retained-host validation looks at instance hosts only, so nothing checks what an edge DPU carries. In v1 Core refuses three things for a VPC that shares address space with another VPC: a public IP placed on the edge, the gateway, and an interconnect attachment. The check runs in both directions. `CreateVpcPrefix` refuses a prefix that would duplicate another VPC's address space while either of the two VPCs holds an edge slot. It also refuses a prefix that overlaps the remote prefixes of an interconnect attachment at the site, because those prefixes are imported untranslated. Stored state that already has an edge slot on such a VPC fails the startup validation, with the gate on or off. This is stricter than G8 on purpose: G7 contains a port-translation fault on one DPU, and nothing contains a duplicate prefix that an edge DPU announces to the border.

Section 3.9 of the load-balancer design says a site gives overlapping gateways different edge pairs. This design keeps that and makes Core do the placement.

### 3.4 The Fix: One Zone per VRF

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 240}}}%%
flowchart TB
    a["prod: 10.20.1.20:40000"]
    b["batch: 10.20.1.20:40000"]
    subgraph edge["Edge DPU"]
        va["VRF vpc_2024501"]
        vb["VRF vpc_2024507"]
        za["Zone for<br/>vpc_2024501<br/>limit 200,000"]
        zb["Zone for<br/>vpc_2024507<br/>limit 200,000"]
        va --> za
        vb --> zb
    end
    leaf["Leaf internet VRF"]
    a --> va
    b --> vb
    za -->|"leaves as<br/>203.0.113.50"| leaf
    zb -->|"leaves as<br/>203.0.113.51"| leaf
```

If HBN sends each VRF's translated flows through that VRF's own zone, the two entries above live in different zones and cannot match each other. Nothing else in the public IP or load-balancer designs changes: same links, same rules, same announcements. The reverse direction should need no new key. A reply arrives on the sub-interface of one VPC, and the sub-interface can select the VRF and with it the zone.

This is the chosen fix for three reasons:

- It removes the cause. The other candidates work around a shared zone and each leaves a case uncovered or adds a second datapath (section 5).
- It gives session limits without more machinery, because OVS already limits per zone (section 3.6).
- It is the smallest change to NICo. Depending on how HBN exposes it, NICo renders one value per VRF or nothing at all.

It is also the one candidate NICo cannot deliver alone. This design assumes HBN's configuration has no way to express it today (open question 1). What NICo needs from HBN, in order of preference:

1. HBN derives the zone from the VRF by itself whenever NAT is enabled. NICo renders nothing and learns that the DPU does this from the HBN version.
2. NVUE gains a per-VRF setting for the translation zone. Core allocates a zone number per VPC on each DPU, in the DPU's network config, the way it allocates an internet link VLAN, and the agent renders it in the VRF's block.

NICo does not write OVS flows itself. HBN owns its OVS pipeline, and this design assumes that flows added beside it would be lost or would conflict when HBN changes its own (open question 1).

**How NICo knows.** The agent reports a capability, `nat_zone_per_vrf`, in the internet observation. It takes it from the HBN version it already reads, unless HBN offers a better signal (open question 1). For shape 2 it also reports the zone it rendered for each VRF. Core treats a DPU as zone-capable only while its latest observation for the current config version says so.

**What changes in Core.** For a zone-capable DPU, G2, G3 and G6 no longer apply. For an edge pair whose two DPUs are both zone-capable, G4 no longer applies and G5 skips that pair. G7 and G8 use the same exemption. G1 stays as it is.

### 3.5 Fallback: Translate Twice for the Gateway

If open question 1 closes without a zone, or stays open for long, the gateway case can still be fixed with rules HBN has today. It is described here so the decision can be taken with both options visible. It is not built unless the zone question is closed without a zone.

- Each host of a VPC with `internetEgress: Gateway` gets a link to a second leaf VRF, `nat-transit`, on its own DPU, shaped like the internet link: a VLAN sub-interface per VPC, a /31, an eBGP session.
- On that sub-interface the host's DPU installs a stateless one-to-one rule per instance address, to an **intermediate address** from an operator pool that is unique in the site, for example a block of `100.64.0.0/10`. The DPU announces the intermediate /32s to the leaf.
- The edge pair joins `nat-transit` with one sub-interface per uplink, in one VRF of its own, and announces a default into it. It port-translates intermediate addresses to each VPC's gateway address, selecting the address by the VPC's intermediate block.

Addresses are unique by the time they reach the shared table, so overlapping VPCs cannot collide there. The host's DPU keeps no state. The edge needs one VRF in total, so the limit of one gateway per link VLAN on an edge pair goes away, and so does the gateway's route-target import into the VPC, which is what blocks prefix reuse in section 3.2.

What it costs: a second VRF and VLAN list on every tray-facing leaf, an intermediate pool with one address per instance address that uses a gateway, one more hop for gateway traffic, and no per-VPC cap, because the edge table is still one zone. It also assumes HBN translates traffic that enters on one uplink sub-interface and leaves on another, which has to be confirmed (open question 3).

### 3.6 Session Limits

**The shared table today.** One table per DPU, one limit. When a host's flows fill the table, new flows of every VRF on that DPU are dropped silently. This design assumes that existing flows continue and nothing leaves untranslated (check N6), so the failure is loss of new connections.

On a host's DPU the table is filled by that host's own instance, so the tenant affects itself, plus any service-VPC interface on the same DPU. On an edge pair, one VPC's flows can use up the table and leave no entries for the other VPCs with a gateway there. That is the case a cap is for.

**With a zone per VRF.** The cap is the OVS zone limit.

- Core sends a limit per VPC in the DPU's network config: `nat_session_limit` on each internet link, and on each gateway VRF on an edge. The value comes from a site default, `fnn.nat.session_limit_per_vpc`, which a provider admin can override per VPC. Tenants cannot change it.
- The agent applies it to the VPC's zone on that DPU and reads the zone's current count back. Whether it does this with `ovs-appctl dpctl/ct-set-limits` inside the HBN container, which it can already reach through `crictl exec`, or through an NVUE setting, depends on what HBN supports (open question 2).
- Enforcement is in the datapath, on the DPU that holds the state. This design expects a flow over the cap to be dropped as it is when the table is full: silently, with existing flows untouched (check N4). Core takes no part in the decision.
- Core refuses a limit, or a new gateway, when the limits of the VPCs on a DPU would add up to more than that DPU's table size, which the agent reports. v1 does not oversubscribe. A VPC at its cap then cannot take entries from another VPC's share.

**What the tenant sees.** A `sessions` block on each source-translation binding and each gateway: `limit`, `inUse`, and `atLimit`, which is true while the last report showed the zone full. Next to it, `newFlowsDropped`, a counter, if HBN can provide one. OVS keeps a count next to each zone limit. This design does not know of a per-zone drop counter in HBN, so that is part of open question 2. Without it the tenant sees `atLimit` and the time it has been true, which is enough to explain refused connections. Hosts get no signal on the wire in either case.

**Before zones exist.** The cap cannot be expressed. v1 does the following in its place:

- The agent reports the DPU's table use and limit, and Core exports them per DPU and shows them on the DPU's bindings and gateways as `sessions.shared: true` with the DPU-wide numbers.
- Core alarms when an edge DPU's table passes a configured share, by default 80 percent.
- A provider admin can pin gateways to pairs, so a tenant that needs a guaranteed table gets a pair of its own.
- Counting entries per VPC by dumping the table and classifying by source prefix is possible, since G4 guarantees the prefixes are distinct. It is not proposed: the dump is expensive on a large table, and it measures without limiting anything.
- The port range of a translation rule is not a cap. Ports can be reused across destinations, so the range bounds flows per destination and leaves the total unbounded.

### 3.7 Service Endpoints

The service endpoint design lets instances in consumer VPCs reach a service in a provider VPC. Consumer VPCs are created by different tenants with no coordination, so many of them use the same prefix, and a guard that refuses overlap would refuse the feature. That design stays out of the shared zone. It uses no port translation:

- On the consumer host's own DPU, a one-to-one rule pair per instance interface rewrites the interface's private address to a site-unique source address. The pair sits on the VPC's own service link sub-interface.
- On each backend's own DPU, listener and reply rules map the service address to the backend, as in the load-balancer design. They sit on the provider VPC's own service link sub-interface.

Both are stateless translation in the sense of section 1.2, and they fall under the same rows of the matrix as one-to-one and listener bindings. The condition is the same too: the rules take no entry in the shared zone while port translation is active elsewhere on the DPU. Checks V1 and V2 of the service endpoint design ask that on a service link, as N1 asks it on an internet link, and that design stops if they fail. G2 to G6 therefore do not count service links, and Core never refuses an endpoint for overlap.

This design puts one constraint on any later change there. Port translation for endpoints on a DPU that serves several consumer VPCs, such as an edge pair, is the unsafe row. It needs zone-capable DPUs, and Core must refuse it on any other DPU. The service endpoint design lists both forms among its alternatives and rejects them for this reason.

### 3.8 Network Config and Status

Additions to the messages of the public IP design. Field numbers are the next free ones after those that design proposes.

```protobuf
message InternetLinkConfig {
  // ...fields from the public IP design...
  optional uint32 nat_zone = 8;            // only if HBN takes a zone per VRF from NVUE
  optional uint32 nat_session_limit = 9;   // 0 or unset: no limit
}

message InternetNetworkStatusObservation {
  // ...fields from the public IP design...
  bool nat_zone_per_vrf = 3;               // this HBN separates VRFs in connection tracking
  optional uint64 session_table_limit = 4; // the DPU's table
  optional uint64 session_table_in_use = 5;
}

message InternetLinkObservation {
  // ...fields from the public IP design...
  optional uint32 nat_zone = 4;
  optional uint64 sessions_in_use = 5;     // per zone; unset while the zone is shared
  optional uint64 new_flows_dropped = 6;   // if HBN reports it
}
```

Older agents leave all of these unset. Core then treats the DPU as not zone-capable and shows no session numbers.

### 3.9 Migration From the Guard Rails to the Fix

```mermaid
stateDiagram-v2
    [*] --> Guarded: v1, checks G2 to G8 apply
    Guarded --> Capable: agent reports nat_zone_per_vrf
    Capable --> Lifted: Core exempts the DPU or the pair
    Lifted --> Guarded: capability no longer reported
    Lifted --> [*]
```

1. **Guarded.** Every DPU starts here. Nothing in this state depends on HBN changes.
2. **Capable.** An HBN release with zones per VRF reaches the DPU through the normal HBN upgrade. This design assumes that moving existing flows from the shared zone to per-VRF zones resets them once (open question 1). An HBN restart already resets translations in flight (public IP design, section 3.11), so the change would add no new kind of disruption.
3. **Lifted.** Core stops applying the overlap checks to that DPU. For an edge pair, both edges must be capable, because the standby must be able to take every gateway the active edge holds.
4. **Back.** If an edge is replaced by a DPU that is not capable while the pair holds overlapping gateways, G7 omits the port-translation rules on that edge and marks the gateways degraded. Core refuses to make that edge active. The operator upgrades it or moves a gateway.

Session limits arrive in the same step. A site sets `fnn.nat.session_limit_per_vpc` at any time, and it takes effect per DPU as each one becomes capable.

### 3.10 Failure Behavior

- **A VPC reaches its session limit.** Its new flows are dropped on that DPU. Its existing flows and every other VPC are unaffected. The binding or gateway shows `atLimit`.
- **The DPU's table is full while zones are shared.** New flows of every VPC on the DPU are dropped. Core raises the DPU alarm, and every binding and gateway on it shows the shared numbers.
- **An overlap is found at render time.** G7: the DPU's port-translation rules are omitted, the objects go to `Error`, and stateless bindings on the DPU keep working unless G6 is in force.
- **The agent stops.** HBN keeps running its last configuration. This design assumes that includes its zones and limits (open question 2). Session numbers in Core go stale and are shown as stale.
- **HBN is downgraded to a release without zones on a lifted DPU.** The agent stops reporting the capability, and G7 applies on the next config. Overlapping gateways on that DPU lose port translation until it is upgraded again.

### 3.11 Validation on Hardware

Each check belongs to the milestone that introduces the behavior and must pass on a DPU before that milestone merges.

- **N1.** With two VPCs on one DPU and stateless bindings in both, no connection-tracking entry is created, with and without port translation elsewhere on the DPU. This decides G6.
- **N2.** With G7 in force, a DPU whose port-translation rules are omitted sends nothing untranslated.
- **N3.** On a zone-capable DPU, two VPCs with the same prefix and the same instance address port-translate flows with identical 5-tuples at the same time. Each leaves with its own public address and each reply reaches its own VPC.
- **N4.** A zone at its limit drops new flows of that VPC only. Existing flows of that VPC and new flows of another VPC continue, in hardware and in software forwarding.
- **N5.** The counts the agent reports match the datapath, and `atLimit` clears when flows expire.
- **N6.** A table at its limit, with zones shared, drops new flows and passes nothing untranslated.

### 3.12 Implementation Milestones

Each step is its own pull request and leaves the tree working on a site with no public pools.

1. This document.
2. Tests that pin G1 for interfaces in two VPCs with one prefix.
3. Core: G2, G3, G5 and G6 with the binding handlers of the public IP design, and G7 for host DPUs. Checks N1, N2.
4. Core: G4, placement and pinning with the `NatGateway` of the load-balancer design, G7 for edges, and G8.
5. Agent and Core: the DPU's table use and limit in the observation, the per-DPU metrics and alarm. Check N6.
6. After HBN provides zones per VRF: the capability, the zone and limit fields, the exemptions, per-VPC session status. Checks N3, N4, N5.
7. Only if open question 1 is closed without zones: the fallback of section 3.5, as its own design.

## 4. Technical Considerations

### 4.1 Security

- **Flows of two VPCs are confused on a shared DPU.** Section 2.1. v1 prevents it with G4 and G7, and zones prevent it afterward.
- **One VPC fills a table that others share.** On an edge pair in v1 this can happen, and Core shows it. A provider admin can give a tenant a pair of its own. With zones, the per-VPC limit and the rule against oversubscription prevent it.
- **An error names another tenant's VPC.** Refusals name only the caller's resources.
- **A check is passed because of a race or old state.** Writers share the `tenant_prefix_overlap` lock. G7 does not trust the writers and runs on every config.
- **Stateful security groups in overlapping VPCs.** No path today because of G1. Open question 5 asks for the zone behavior so that a later change to G1 does not open one.

### 4.2 Observability

Per DPU: table limit and use, whether zones are per VRF, port-translation rules omitted by G7. Per binding and gateway: session limit, use, `atLimit`, and dropped new flows where HBN reports them. Metrics: refusals by check, objects in `Error` by check, edge DPUs above the alarm share, VPCs at their limit.

### 4.3 Scale

- **Zones.** One per VRF with translation on a DPU. A host's DPU has at most one per link VLAN. An edge DPU has one per gateway. OVS zone numbers are 16 bits wide, which is far above either. Open question 1 asks which part of that range NICo may use.
- **Limits.** One OVS zone limit per VRF with translation. The sum on a DPU stays within the DPU's table.
- **Edge pairs in v1.** The number of pairs a site needs grows with the largest set of mutually overlapping VPCs that all want a gateway. With prefix reuse common, that set is large, which is the argument for the fix and against treating G4 as permanent.
- **Core.** The overlap test runs over the VPCs of one DPU or one edge pair, a handful to a few dozen, under a lock the same writers already take.

### 4.4 Acceptance Criteria

1. An instance with interfaces in two VPCs that share a prefix is refused, with the overlap gate on and off.
2. A gateway is refused on an edge pair that serves an overlapping VPC, and placed on another pair when one exists.
3. A prefix that would create an overlap between two gateways on one pair is refused.
4. A DPU whose stored state violates G2 or G4 renders no port-translation rule and reports the objects in `Error`.
5. One-to-one and listener bindings in overlapping VPCs behave as the matrix says once N1 has decided G6.
6. On zone-capable DPUs, overlapping VPCs port-translate on one DPU independently, and a VPC at its limit affects only itself.
7. A tenant can read its session limit and use on each binding and gateway.
8. Sites without public pools behave as before.

## 5. Alternatives Considered

| Candidate | Fixes host DPU | Fixes edge pair | Per-VPC cap | Needs that does not exist today |
|---|---|---|---|---|
| (a) Zone per VRF in HBN. Chosen. | Yes | Yes | Yes, OVS zone limit | HBN: a zone per VRF, derived or configurable. HBN: a way to set and read zone limits. |
| (b) A translation function chained in front of HBN through DPF | Yes | Yes | Depends on the function | DPF: a chain that puts a service between a physical port and HBN's uplink. A supported translation service that separates state per VLAN. More scalable functions in the flavor. |
| (c) Move port translation for overlapping VPCs to an edge pair | Moves it | No | No | Nothing new, and it fixes nothing by itself. |
| (d) Translate twice through a unique intermediate range | Not needed there | Yes | No | Leaf: a second VRF and VLAN list. HBN: translation between two uplink sub-interfaces, to confirm. |

**(a) Zone per VRF.** Section 3.4. The risk is the dependency: NICo cannot schedule it. The guard rails are complete without it, so a late answer delays features and leaves isolation intact.

**(b) A translation function in front of HBN.** DPF can chain services, and NICo's flavor already defines the chain from `p0` to HBN's `p0_if`. A function placed between them would see each VPC's internet-link traffic with that VPC's VLAN tag and could keep one table or namespace per VLAN, with HBN doing no stateful translation at all. Whether DPF can build that chain is open question 7. It is not chosen because:

- Every underlay packet of the DPU, VXLAN included, would cross the function, so it must be transparent and offloaded for traffic it has no interest in.
- It is a second datapath to size, upgrade and observe, for a function HBN already has.
- NICo deploys no such service today. The extra services it knows are the BF4 Astra ones, and tenant extension services attach behind HBN through service-VPC slots, where they cannot see the uplink.
- This design assumes a flavor change of this kind means reprovisioning DPUs (open question 7).
- HBN finds its uplinks through the `hbn_uplink` marking on the port it is chained to. Whether that still holds with a service in between is part of open question 7.

**(c) Port translation on an edge pair.** This is the shared NAT gateway. Each VPC does arrive in its own VRF and leave on its own sub-interface with its own public address. The collision remains, because the connection-tracking lookup is keyed on the packet's 5-tuple in the shared zone and the VRF plays no part in it. Moving translation to the edge also puts every tenant in one table, which makes the session-limit problem worse. It is the right place for a shared address and the wrong fix for overlap.

**(d) Translate twice.** Section 3.5. It is the best option that needs nothing new from HBN, if open question 3 is answered with yes, and it has a side benefit in removing the gateway's route-target import. It is kept as the fallback and not chosen first because it adds a leaf VRF, an address pool and a hop to work around something a zone removes, and it still leaves the edge table shared.

**Refuse overlap permanently.** The guard rails as the final answer. Sites that enable prefix reuse would need an edge pair per overlapping VPC that wants a gateway.

**Narrow the checks to instance addresses.** Section 3.1. Fewer refusals, but the answer would change with every address allocation, and tenants choose their own addresses.

**Cap sessions in Core.** Core does not see flows. Any cap it enforced would be a cap on bindings, which does not bound flows.

## 6. Relationship to Other Work

- **VPC public IPs and internet egress.** This document replaces the third assumption of section 1.3.1 with sections 1.3.1 and 2.2 here, and refusal 8 of section 3.3 with G1, G2, G3, G5 and G6. It adds G7 to section 3.8, the session fields to sections 3.8 and 3.9, and N1 to N6 to section 3.14, where N3 extends V9 to overlapping prefixes. It answers open question 4 of that design for the per-VPC part and leaves the flavor's table size open.
- **VPC load balancing and shared NAT gateway.** This document replaces the overlap sentences in sections 1.3.1 and 3.9 with G4, G5, G7 and Core-side placement, and the last bullet of section 4.3 with section 4.3 here. Section 3.7 there is unchanged: listener rules stay stateless.
- **VPC interconnect.** Unchanged. Its rule that an attachment disqualifies a VPC from prefix reuse is applied here to the gateway's import (section 3.2).
- **Tenant prefix overlap checks.** Used as they are. This design adds callers of the same lock and the same overlap test, and asks one question about internet links (open question 4).
- **VPC service endpoints.** Uses stateless rules only, on service links, so no guard rail here applies to it (section 3.7). Its checks V1 and V2 ask the question of N1 on a service link.
- **Service-VPC slots.** G2 and G3 add the service-VPC interfaces that instance admission does not load.

## 7. Open Questions

Questions 1 to 3 and 5 are for HBN and DPF maintainers.

1. **Zone per VRF.** Can HBN assign a connection-tracking zone per VRF for translated flows? If so, is it derived by HBN or set through NVUE, and from which release? If it is set through NVUE, what is the range of zone numbers NICo may use? Do flows in the shared zone reset when a DPU moves to zones per VRF? Is there any supported way to add connection-tracking flows beside HBN's own pipeline?
2. **Zone limits and counters.** Does HBN's datapath honor OVS zone limits for flows offloaded to hardware as well as flows in software? Should NICo set them with `ovs-appctl` inside the HBN container or through NVUE, and do they survive an HBN restart? Is there a per-zone or per-table counter of new flows dropped at the limit, and how should the agent read the table's limit and current use?
3. **Fallback datapath.** Does HBN translate traffic that enters on one uplink sub-interface and leaves on another in the same VRF? Section 3.5 depends on it.
4. **Prefix reuse and edge services.** Should an internet link leave a VPC eligible for tenant prefix overlap, as proposed, and should the gateway's route-target import disqualify it, as proposed?
5. **Stateful security groups.** Do reflexive ACL entries use the same zone as translation, and are they per VRF? Do they count against the same table limit?
6. **Prefix or address.** Is refusing on prefixes acceptable for v1, or should G2 to G5 compare the addresses that are translated?
7. **Service chaining.** Can a DPUServiceChain place a service between a physical port and HBN's uplink interface and keep the `hbn_uplink` marking valid? Does adding such a service to the flavor mean reprovisioning DPUs? The answers close candidate (b). The design does not plan to use it.
8. **Oversubscription.** v1 keeps the sum of per-VPC limits within the DPU's table. Should a site be able to oversubscribe an edge pair, and by how much?
9. **Startup behavior.** G8 marks objects and lets Core start. The existing overlap validation blocks startup. Is the difference acceptable?
