# NAT When VPCs With Overlapping Prefixes Share a DPU

## Software Design Document

Statements about current behavior describe `main` at commit `836080a9b77a04cf38c7f81323833c8dfce6a244`.

Requirement: [#10742](https://github.com/dsx-ai-factory/infra-controller/issues/10742), related to [#2446](https://github.com/dsx-ai-factory/infra-controller/issues/2446). #2446 asks for overlapping tenant address space across isolated VPCs in general and leaves their internet NAT to the operator, while this design takes up that NAT on a DPU the VPCs share. It amends the public IP design and the load-balancer design for [#10319](https://github.com/dsx-ai-factory/infra-controller/issues/10319) (section 6).

## Summary

A site that enables prefix reuse can have VPCs of different tenants on the same private range, such as `10.0.0.0/16`. If two of them port-translate on one DPU, HBN keeps the state of both in one connection-tracking zone, so a flow of one VPC can take the other VPC's translation and a reply can be delivered into the wrong VPC. That breaks tenant isolation, and no existing check in Core covers the GW DPUs, which carry many VPCs. Until HBN keeps that state per VRF, Core has to refuse these configurations, which costs the affected VPCs a shared egress address, public IPs placed on the GW DPUs and interconnect attachments.

- HBN's translation rules are not VRF-aware, and every VRF on a DPU shares one connection-tracking zone. Port translation is the only VPC service that keeps state there, so it is the only one that breaks when two VPCs on one DPU use the same private addresses. One-to-one public IPs and load-balancer listeners are stateless and bound to a per-VPC sub-interface, so they keep working (check N1).
- Port translation is the `NatGateway`. It has two forms. With an `address`, the GW DPUs (gateway DPUs) of the VPC's group translate the whole VPC to that address. Without one, each tray DPU translates its own instance to an address of its own.
- On a tray DPU the unsafe case cannot be built today. Core already refuses an instance whose VPCs overlap, with or without the tenant prefix overlap gate. This design makes port translation depend on that rule explicitly and repeats the test where a gateway is created.
- The GW DPUs have no instance, so no existing check covers them. A VPC that shares address space with another VPC gets no slot on the GW DPUs, which means no gateway with an address, no public IP placed on the GW DPUs and no interconnect attachment. A VPC that holds a slot cannot come to share address space.
- Core repeats the overlap test every time it builds a DPU's network config. When it fails, Core leaves the port translation of the affected VPCs out of the config and the gateway reads `error` with the reason. Stateless rules of the same VPC stay.
- The fix is one connection-tracking zone per VRF in HBN. It removes the collision on every DPU, and OVS can limit each zone, so it also gives a per-VPC session cap. This design assumes HBN's configuration cannot express a zone per VRF today (open question 1). It states what NICo needs from HBN and keeps the guard rails until then.
- If HBN cannot provide zones per VRF, the fallback for the gateway on the GW DPUs translates twice: a stateless one-to-one rule on each host's own DPU maps the instance to a site-unique intermediate address, and the GW DPUs port-translate addresses that no longer overlap. It uses only rules HBN has today, subject to open question 3, and costs a second leaf VRF and an address pool.
- The service endpoint design uses stateless rules only, so overlapping consumers and providers need no guard there (section 3.7).

## 1. Introduction

The public IP design translates a public address one-to-one on a DPU, and a `NatGateway` gives a VPC port-translated egress, on the site's GW DPUs or on each tray DPU. The sibling designs state the constraint and its refusals: the VPCs that port-translate on one DPU need prefixes that don't overlap. This design gives the failure cases, the full set of checks, what happens to the connection table when one tenant fills it, and how the constraint is lifted.

NICo also lets VPCs reuse a prefix. With `tenant_prefix_overlap_enabled`, two FNN VPCs can hold the same tenant-managed `VpcPrefix` when their routing keeps them isolated. The setting is off by default, and turning it on also needs `vpc_isolation_behavior = "mutual_isolation"` with no site-global VPC VNI, no site-wide route targets and no site anycast prefixes, so reuse is a mode of the whole site (section 1.3.2). A site that turns this on will have many VPCs on `10.0.0.0/16`, and the first tenant who asks for a shared egress address for two of them meets the constraint.

### 1.1 Purpose

The design has four parts: which services the problem reaches, how Core keeps it from being built, how it goes away, and how one VPC can use up the table of others.

1. A matrix of which VPC service is safe when two VPCs on one DPU overlap.
2. The v1 guard rails in Core, as exact checks with their call sites, and what a tenant reads when one applies.
3. The fix, with the alternatives compared and the questions each one raises for HBN and DPF maintainers.
4. Session limits: why a per-VPC cap needs the fix.

### 1.2 Definitions

- **Overlap.** Two VPCs overlap when any retained prefix of one contains, or is contained by, any retained prefix of the other, in the same address family. This is the test `prefixes_overlap_across_vpcs` applies in `crates/api-core/src/handlers/tenant_prefix_overlap.rs`. Retained prefixes include ones being deleted.
- **GW DPU (gateway DPU).** A DPU listed in the site's `gw_dpus`, in a server that runs no instance. GW DPUs come in groups, and a VPC lives on one group. Each has operator-provisioned internet slots and interconnect slots. A VPC with a public IP placed on the GW DPUs or a `NatGateway` with an `address` holds one internet slot on every GW DPU of its group.
- **Tray DPU.** The DPU in front of a tenant host. With `public_ip_placement = "tray"` it carries an internet link for each VPC of its instance that needs one.
- **VPCs on a DPU.** On a tray DPU: the VPCs of the instance's interfaces in its current network configuration and in both sides of a pending network update. On a GW DPU: every VPC that holds a slot there.
- **Port translation.** Source translation with ports, which is what a `NatGateway` renders. A gateway with an `address` is rendered on the GW DPUs of its VPC's group and translates the VPC's private prefixes to that address. A gateway without an `address` is distributed egress: each tray DPU translates its own instance to an egress address the site picks for that DPU and VPC from `tray_internet.egress_pool`. Port translation is the only stateful translation in these designs.
- **Stateless translation.** One-to-one public IPs, load-balancer listener rules with their reply rules, and the rules of the service endpoint design.
- **Zone.** An OVS connection-tracking zone. Entries in different zones never match each other.

### 1.3 Scope

In scope: IPv4, FNN VPCs, DPUs running HBN, the public IPs, load balancers and NAT gateways of the sibling designs, and how the rules of the service endpoint design relate to the shared zone.

Out of scope: BF4 Astra, which does not run HBN. IPv6, which these designs do not translate. Changing the instance admission rule that keeps overlapping VPCs off one instance (section 3.2). Session synchronization between GW DPUs.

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
- When the table is full, existing flows continue and nothing leaves untranslated (check N5).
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

The running example of the sibling designs has tenant `acme` with VPC `prod`, `10.20.0.0/16`, VNI 2024501. Add a second VPC, `batch`, VNI 2024507, that reuses `10.20.0.0/16` under the tenant prefix overlap rules. Suppose each had a `NatGateway` with an `address`: `203.0.113.50/32` for `prod` and `203.0.113.51/32` for `batch`. Every GW DPU would render both.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 240}}}%%
flowchart TB
    a["prod: db-1<br/>10.20.1.20:40000<br/>to 198.51.100.7:443"]
    b["batch: job-1<br/>10.20.1.20:40000<br/>to 198.51.100.7:443"]
    subgraph gw["GW DPU"]
        va["VRF vpc_2024501<br/>rule: translate to<br/>203.0.113.50"]
        vb["VRF vpc_2024507<br/>rule: translate to<br/>203.0.113.51"]
        ct["One connection-tracking<br/>zone, one entry<br/>for this 5-tuple"]
        va --> ct
        vb --> ct
    end
    leaf["Border"]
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

The same reasoning applies to one tray DPU if its instance had interfaces in two overlapping VPCs with distributed egress in either.

### 2.2 The Matrix

Two VPCs on one DPU overlap. Which function still works:

| Function | State kept in the shared zone | Result | Condition or reason |
|---|---|---|---|
| One-to-one public IP | None | Safe | Each VPC has its own sub-interface toward the leaf or the border, and the rule is bound to it. Check N1 confirms that one-to-one flows take no connection-tracking entry while port translation is active on the same DPU. |
| Load-balancer listener and reply rules | None | Safe | The rules match the VIP and L4 ports on the VPC's own sub-interface. Health checks run inside the VPC's VRF and are not affected. |
| Distributed egress: a `NatGateway` without an `address`, on each tray DPU | One entry per flow | Unsafe | Two VPCs with the same instance address produce the same 5-tuple. Cannot arise from instance interfaces today (section 3.2). |
| A `NatGateway` with an `address`, on the GW DPUs of its group | One entry per flow, for every such gateway on the group | Unsafe | The GW DPUs serve many VPCs. Each VPC having its own internet slot and its own address does not help, because the shared zone holds one entry for a 5-tuple whichever VRF the packet is in. |
| Service-endpoint rules: a one-to-one pair on the consumer's DPU, listener and reply rules on the backend's DPU | None | Safe | Each VPC's rules sit on its own service link sub-interface. The service endpoint design uses no port translation (section 3.7). |
| Port translation for endpoints on a DPU that serves several consumer VPCs. Not used by the service endpoint design. | One entry per flow | Unsafe | Consumers of one service routinely overlap, so this case cannot be handled by refusing it (section 3.7). |

Two things next to NAT are affected by the table and its limit:

- **Stateful security groups.** This design assumes their entries count against the same table. Whether they also use the same zone as translation is open question 5. If they do, a reply in one VRF could match an `established` entry that another VRF created. Instance admission keeps overlapping VPCs off a tray DPU, so this has no path today.
- **Flows of a host that fills the table.** Section 3.6.

### 2.3 Where the Problem Lives

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 250}}}%%
flowchart TB
    subgraph host["A tray DPU"]
        h1["VPCs: those of<br/>one instance.<br/>Overlap refused by<br/>instance admission"]
        h2["Port translation:<br/>that instance's<br/>addresses only"]
    end
    subgraph gw["A GW DPU"]
        e1["VPCs: every VPC<br/>with a slot.<br/>No instance, so no<br/>existing check"]
        e2["Port translation:<br/>every host of every<br/>VPC with a gateway<br/>that has an address"]
    end
    subgraph ep["A DPU with service links"]
        s1["VPCs: consumers and<br/>providers of services.<br/>Overlap is the<br/>normal case"]
        s2["Stateless rules only,<br/>nothing in the<br/>shared zone"]
    end
    host ~~~ gw
    gw ~~~ ep
```

The tray DPU is protected by a rule that already exists for another reason. The GW DPU has no check, and v1 adds them there. Refusing overlap on service links would refuse the feature, so the service endpoint design keeps every rule stateless and needs no check (section 3.7).

### 2.4 Worked Example

Tenant A has VPC `alpha`, VNI 2024601, and tenant B has VPC `beta`, VNI 2024602. Both use `10.0.0.0/16` under their own tenant-managed site prefixes, which the tenant prefix overlap rules admit, and both VPCs live on the same GW group. Each tenant runs an instance at `10.0.1.10`. An instance has one machine, so the two instances sit behind different tray DPUs, and the only DPU the two VPCs can share is a GW DPU.

Each tenant asks for a `NatGateway` with an address: `203.0.113.10` for `alpha` and `203.0.113.20` for `beta`. If both were rendered, both instances could open TCP `10.0.1.10:40000` to `198.51.100.7:443` and reach a GW DPU with the same 5-tuple, one in VRF `vpc_2024601` and one in `vpc_2024602`. In the shared zone the second flow matches the entry of the first, so `beta`'s traffic can leave as `203.0.113.10` and the reply to it can be delivered into `alpha` (section 2.1).

What Core does in v1:

1. Both VPCs already hold `10.0.0.0/16`, so the GW slot rule refuses both gateways with `VPC <id> shares address space with another VPC and cannot use the shared GW DPUs`. Each tenant reads only its own VPC's ID, and nothing is created.
2. If `alpha` took its gateway before `beta` had the prefix, the request that fails is `beta`'s `CreateVpcPrefix` for `10.0.0.0/16`, because `alpha` holds a GW slot (section 3.3).
3. Each tenant can ask for a `NatGateway` without an address. G2 passes, because neither instance has an interface in the other VPC, which G1 would refuse anyway. `alpha`'s tray DPU translates to an address such as `203.0.113.130` and `beta`'s to `203.0.113.131`, both from `tray_internet.egress_pool`, so the two flows sit in the tables of two different DPUs (section 3.2).
4. If stored state already held both gateways, for example from a version without these checks, G5 leaves port translation for both VPCs out of the GW DPU configs, and both gateways read `error` with the message of section 3.1.1.

With a zone per VRF (section 3.4), the two flows get entries in the zones of `vpc_2024601` and `vpc_2024602`, which never match each other, so `alpha` leaves as `203.0.113.10` and `beta` as `203.0.113.20`. Lifting the guard rails on DPUs that report this capability is later work (section 7), and with it both gateways could be accepted. Each VPC's zone can then also carry its own session limit (section 3.6).

## 3. Detailed Design

### 3.1 Guard Rails in Core

The checks G2 to G5 use the overlap test of section 1.2 on retained prefixes, loaded with `db::vpc_peering::get_retained_prefixes_by_vpcs`. Every writer takes `db::tenant_prefix_overlap::lock_checks` before any resource lock, as the VPC prefix, peering and instance writers already do, so a prefix and a gateway created at the same moment cannot pass each other. A refusal by G2, G3 or G4 returns `FAILED_PRECONDITION` with the message `VPC <id> would be port-translated on a DPU next to another VPC with overlapping address space`. The refusals of the GW slot rule in section 3.3 return `INVALID_ARGUMENT`, and so does G1. Every refusal names only the caller's own resources, because the conflicting VPC can belong to another tenant. `overlap_error` already follows that rule.

A `NatGateway` meets the checks in the order below. Refusals happen at create and leave nothing behind, and G5 runs again on every config Core builds for a DPU that renders the gateway.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    req["CreateNatGateway"]
    addr{"With an<br/>address?"}
    g2["G2: does an instance of<br/>the VPC also have an<br/>interface in an<br/>overlapping VPC?"]
    slot["GW slot rule: does the<br/>VPC share address space<br/>with any other VPC?"]
    g3["G3: does the VPC overlap<br/>another VPC with a<br/>gateway that has an<br/>address?"]
    refuse["Refused with<br/>FAILED_PRECONDITION.<br/>Nothing is created"]
    refgw["Refused with<br/>INVALID_ARGUMENT.<br/>The tenant can ask<br/>again without an<br/>address (section 3.3)"]
    tray["Accepted. Each tray DPU<br/>translates its own<br/>instance"]
    gw["Accepted. The VPC takes<br/>a slot on every GW DPU<br/>of its group"]
    g5["G5, on every DPU config:<br/>do VPCs translated on<br/>this DPU overlap?"]
    off["Port translation left<br/>out on this DPU. Gateway<br/>reads error with the reason"]
    on["Rendered. Gateway reads<br/>ready once every DPU<br/>reports it applied"]
    req --> addr
    addr -->|"no"| g2
    addr -->|"yes"| slot
    g2 -->|"yes"| refuse
    slot -->|"yes"| refgw
    slot -->|"no"| g3
    g3 -->|"yes"| refuse
    g2 -->|"no"| tray
    g3 -->|"no"| gw
    tray --> g5
    gw --> g5
    g5 -->|"yes"| off
    g5 -->|"no"| on
    off -->|"overlap<br/>removed"| on
```

**G1. An instance's VPCs do not overlap.** This is `validate_instance_network`, unchanged. Port translation on a tray DPU now depends on it, so this design adds a test that pins it for the case that matters here: an instance with a physical function in one VPC and a virtual function in another VPC with the same prefix is refused.

**G2. Distributed egress on a tray DPU.** `CreateNatGateway` without an `address` is refused when any instance of the VPC also has an interface in a VPC that overlaps it. The test looks at every instance of the VPC, at its current network configuration and at both sides of a pending network update. The same refusal applies when the other VPC of the instance asks for distributed egress. G1 already keeps such an instance from being created, so G2 matters for stored state that predates G1.

**G3. A gateway on the GW DPUs.** `CreateNatGateway` with an `address` is refused when the VPC overlaps any other VPC that has a gateway with an `address`. A GW DPU renders only the gateways of its own group, so the test is wider than the collision. A narrower test per group is later work (section 7). The gateway also needs an internet slot on every GW DPU, and the GW slot rule of section 3.3 refuses the slot for a VPC that shares address space with any other VPC. That rule is the wider one, so for prefixes that entered through the API it decides first, and G3 matters for stored state that predates it.

**G4. A new prefix.** `CreateVpcPrefix` is refused when the VPC has a gateway with an `address` and the new prefix overlaps another VPC that has one too. The check runs in the `CreateVpcPrefix` handler in `crates/api-core/src/handlers/vpc_prefix.rs`, after `validate_vpc_prefix_overlaps` and under the lock that handler already holds. A tray DPU needs no check here: a prefix that overlaps another VPC of an instance is already refused. Attaching a network segment with a direct prefix needs none either, because that path already refuses a direct prefix that overlaps a VPC prefix.

**G5. At render time.** When Core builds a DPU's network config in `GetManagedHostNetworkConfig`, under the shared `lock_config` lock it already takes, it repeats the overlap test for that DPU. On a GW DPU it tests the VPCs whose gateways it is about to render. On a tray DPU it tests the VPCs of the instance, for each VPC with distributed egress. For every VPC that fails, Core leaves `nat_gateway` out of that VPC's `GwVpc` or `TrayInternetLink`. On a GW DPU that is both sides of the overlap. The public IPs, load-balancer rules and interconnects of the VPC are stateless and stay in the config. An internet slot or a tray internet link with nothing else on it is left out too, so the VPC gets no default route toward a DPU that would not translate. Traffic that would have been translated has no rule and no path, which fails closed (check N2). The gateway reads `error` with the reason (section 3.1.1). This catches state that predates the checks, a replica running an older version, and a legacy overlap between operator-managed prefixes, which the retained-host check skips while the gate is off.

The checks are conservative in one respect. Two overlapping VPCs collide only when translated instance addresses are equal, and the checks refuse on prefixes. Addresses change with every allocation and a prefix test is stable, so v1 keeps the prefix test (open question 6).

#### 3.1.1 What a Tenant Reads

A `NatGateway` has a `status` with a `state` (`pending`, `ready`, `error` or `deleting`) and a `message` with the reason. The gateway is `ready` when every DPU that renders it reported it applied.

When G5 leaves a gateway out of a DPU's config, Core records that as the DPU's report for the gateway, against the config version it just built. An error from any DPU decides the gateway's state. The tenant reads:

```
status.state:   NAT_GATEWAY_STATE_ERROR
status.message: DPU <machine id>: port translation is off on this DPU: the VPC's
                address space overlaps another VPC that is translated on the same DPU
```

The message names the DPU and the tenant's own VPC only. The gateway stays in `error` for as long as Core leaves it out, whatever else the DPU reports. Public IPs and load balancers of the same VPC keep their own state, because their rules stay in the config.

When the overlap is removed, the next config contains the port translation again. The DPU reports it applied and the gateway reads `NAT_GATEWAY_STATE_READY` with no message.

A refused create leaves nothing behind: no gateway and no slot on the GW DPUs.

### 3.2 The Tray DPU

G1 means a tray DPU never carries two overlapping VPCs through tenant interfaces. Distributed egress there only ever sees the addresses of one instance, which are distinct. The constraint is therefore met by an existing rule for every case except service-VPC interfaces, and sites that enable service-VPC slots cannot enable tenant prefix overlap.

This design does not propose relaxing G1. A host with interfaces in two VPCs that share a prefix has two connected routes for one prefix in its own routing table, which is a problem for the host before it is one for the DPU. If a later design relaxes G1, port translation on that DPU needs the fix in section 3.4 first.

One interaction needs a decision. The tenant prefix overlap rules admit a duplicate prefix only for VPCs whose routing cannot connect them: no extra route targets, no leaks, no anycast. A tray internet link adds a path that is in none of those lists. This design proposes that a tray internet link does not disqualify a VPC from prefix reuse: its routes never enter EVPN, and what it carries is per host and either stateless or covered by G1 and G2. A VPC that reuses a prefix can therefore have public IPs, load balancers and distributed egress on its trays. A slot on the GW DPUs does disqualify it in v1 (section 3.3, open question 4).

### 3.3 The GW DPUs in v1

A VPC that shares address space with another VPC cannot have a gateway with an `address` in v1 at all, because it gets no slot on the GW DPUs. A site that needs egress for overlapping VPCs uses distributed egress: a `NatGateway` without an `address`, where each tray DPU leaves with its own address. A single egress address shared by the hosts of such a VPC needs the fix in section 3.4.

A GW DPU carries every VPC that holds a slot on it and takes routes from the border and from interconnect peers, and the retained-host validation looks at instance hosts only, so nothing else checks what a GW DPU carries. In v1 Core refuses three things for a VPC that shares address space with another VPC: a public IP placed on the GW DPUs, the gateway with an `address`, and an interconnect attachment. The refusal reads `VPC <id> shares address space with another VPC and cannot use the shared GW DPUs`. The check runs in both directions. `CreateVpcPrefix` refuses a prefix that would duplicate another VPC's address space while either of the two VPCs holds a GW slot. It also refuses a prefix that overlaps the remote prefixes of an interconnect attachment at the site, because those prefixes are imported untranslated. The other order is refused by the interconnect design: an attachment whose remote prefix overlaps any stored VPC or segment prefix is refused at create (check 8 in section 3.6 of [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)). An attachment has no update, so its remote prefixes cannot change into an overlap later. Stored state that already has a GW slot on such a VPC fails the startup validation, with the gate on or off. Startup blocks on this and does not block on a port-translation overlap: G5 contains a port-translation fault on one DPU, and nothing contains a duplicate prefix that a GW DPU announces to the border.

A VPC's internet slots are freed when it has no gateway and no GW-placed public IP left, and only after every GW DPU of its group reports a config without the VPC. Once a VPC holds no slot, the prefix refusal no longer applies to it.

**Connection state left behind.** Entries in a shared zone outlive the rules that made them, and an established TCP entry can be kept for a day or more. A VPC that later takes the same prefix and a slot on that DPU could match one of them with the same 5-tuple and leave with the old VPC's address. So when a DPU drops a port translation, it removes the connection-tracking entries that translate to the translation's address before it reports the config. On a GW DPU that is the gateway's address, and on a tray DPU the egress address of the link. The address is held after the release and belongs to one VPC, so it selects that VPC's entries and no other. Core already waits for the report before it frees the slot or the link. The same holds when a VPC keeps its gateway and deletes a prefix the gateway translates. The DPU removes the entries whose original source is in that prefix and that translate to the gateway's address before it reports the config without the prefix, and Core counts the prefix as retained for the VPC until every DPU of the gateway reported that config. How the agent removes the entries inside HBN is open question 8, and check N6 tests it.

### 3.4 The Fix: One Zone per VRF

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 240}}}%%
flowchart TB
    a["prod: 10.20.1.20:40000"]
    b["batch: 10.20.1.20:40000"]
    subgraph gw["GW DPU"]
        va["VRF vpc_2024501"]
        vb["VRF vpc_2024507"]
        za["Zone for<br/>vpc_2024501"]
        zb["Zone for<br/>vpc_2024507"]
        va --> za
        vb --> zb
    end
    leaf["Border"]
    a --> va
    b --> vb
    za -->|"leaves as<br/>203.0.113.50"| leaf
    zb -->|"leaves as<br/>203.0.113.51"| leaf
```

If HBN sends each VRF's translated flows through that VRF's own zone, the two entries above live in different zones and cannot match each other. Nothing else in the public IP or load-balancer designs changes: same links, same rules, same announcements. The reverse direction should need no new key. A reply arrives on the sub-interface of one VPC, and the sub-interface can select the VRF and with it the zone.

This is the chosen fix:

- It removes the cause. The other candidates work around a shared zone and each leaves a case uncovered or adds a second datapath (section 5).
- It gives session limits without more machinery, because OVS already limits per zone (section 3.6).
- It is the smallest change to NICo. Depending on how HBN exposes it, NICo renders one value per VRF or nothing at all.

It is also the one candidate NICo cannot deliver alone. This design assumes HBN's configuration has no way to express it today (open question 1). What NICo needs from HBN, in order of preference:

1. HBN derives the zone from the VRF by itself whenever NAT is enabled. NICo renders nothing.
2. NVUE gains a per-VRF setting for the translation zone, and NICo renders a zone number in each VRF's block.

NICo does not write OVS flows itself. HBN owns its OVS pipeline, and this design assumes that flows added beside it would be lost or would conflict when HBN changes its own (open question 1).

The guard rails stay in force on every DPU until HBN provides this. Detecting it on a DPU and lifting the guard rails there is later work (section 7).

### 3.5 Fallback: Translate Twice for the Gateway

If open question 1 closes without a zone, or stays open for long, the gateway on the GW DPUs can still be fixed with rules HBN has today. It is not built unless the zone question is closed without a zone.

- Each host of a VPC whose `NatGateway` has an `address` gets a link to a second leaf VRF, `nat-transit`, on its own DPU, shaped like the tray internet link: a VLAN sub-interface per VPC, a /31, an eBGP session.
- On that sub-interface the host's DPU installs a stateless one-to-one rule per instance address, to an **intermediate address** from an operator pool that is unique in the site, for example a block of `100.64.0.0/10`. The DPU announces the intermediate /32s to the leaf.
- The GW DPUs join `nat-transit` with one sub-interface per uplink, in one VRF of their own, and announce a default into it. They port-translate intermediate addresses to each VPC's gateway address, selecting the address by the VPC's intermediate block.

Addresses are unique by the time they reach the shared table, so overlapping VPCs cannot collide there. The host's DPU keeps no state. The GW DPU needs one VRF in total and no longer carries the VPC's own routing instance, so the gateway takes no internet slot and the GW slot rule of section 3.3 has nothing to protect for it.

What it costs: a second VRF and VLAN list on every tray-facing leaf, an intermediate pool with one address per instance address that uses a gateway, one more hop for gateway traffic, and no per-VPC cap, because the GW DPU's table is still one zone. It also assumes HBN translates traffic that enters on one uplink sub-interface and leaves on another, which has to be confirmed (open question 3).

### 3.6 Session Limits

**The shared table today.** One table per DPU, one limit. When a host's flows fill the table, new flows of every VRF on that DPU are dropped silently. This design assumes that existing flows continue and nothing leaves untranslated (check N5), so the failure is loss of new connections.

On a tray DPU the table is filled by that host's own instance, so the tenant affects itself, plus any service-VPC interface on the same DPU. On a GW DPU, one VPC's flows can use up the table and leave no entries for the other VPCs with a gateway there. That is the case a cap is for.

**With a zone per VRF.** The cap is the OVS zone limit, enforced in the datapath on the DPU that holds the state. This design expects a flow over the cap to be dropped as it is when the table is full: silently, with existing flows untouched (check N4). Setting a limit per VPC and showing its use to the tenant is later work (section 7).

**Before zones exist.** The cap cannot be expressed.

- Distributed egress keeps each instance's flows in its own tray DPU's table, so a tenant that needs a table of its own uses a `NatGateway` without an `address`.
- Counting entries per VPC by dumping the table and classifying by source prefix is possible, since the GW slot rule keeps the prefixes on a GW DPU distinct. It is not proposed: the dump is expensive on a large table, and it measures without limiting anything.
- The port range of a translation rule is not a cap. Ports can be reused across destinations, so the range bounds flows per destination and leaves the total unbounded.

### 3.7 Service Endpoints

The service endpoint design lets instances in consumer VPCs reach a service in a provider VPC. Consumer VPCs are created by different tenants with no coordination, so many of them use the same prefix, and a guard that refuses overlap would refuse the feature. That design stays out of the shared zone. It uses no port translation:

- On the consumer host's own DPU, a one-to-one rule pair per instance interface rewrites the interface's private address to a site-unique source address. The pair sits on the VPC's own service link sub-interface.
- On each backend's own DPU, listener and reply rules map the service address to the backend, as in the load-balancer design. They sit on the provider VPC's own service link sub-interface.

Both are stateless translation in the sense of section 1.2, and they fall under the same rows of the matrix as one-to-one public IPs and listener rules. They rest on the same fact: the rules take no entry in the shared zone while port translation is active elsewhere on the DPU. The service endpoint design checks that on a service link, as N1 checks it on an internet link. G2 to G5 therefore do not look at service links, and Core never refuses an endpoint because two VPCs overlap.

This design puts one constraint on any later change there. Port translation for endpoints on a DPU that serves several consumer VPCs, such as a GW DPU, is the unsafe row. It needs a zone per VRF, and Core must refuse it on any DPU without one. The service endpoint design lists both forms among its alternatives and rejects them for this reason.

### 3.8 Failure Behavior

- **The DPU's table is full.** New flows of every VPC on the DPU are dropped. Existing flows continue.
- **An overlap is found at render time.** G5: the port translation of the affected VPCs is left out of that DPU's config, their gateways read `error` with the message of section 3.1.1, and the stateless rules of the same VPCs keep working.
- **A VPC with a GW slot is found to share address space at startup.** Core does not start (section 3.3). The operator removes the duplicate prefix or the VPC's GW objects.
- **The agent stops.** HBN keeps running its last configuration. Once the DPU's last report is older than `gw_report_stale_after` (default 3 minutes), the gateway keeps its state and its message says it is not confirmed since that report and names the DPU.

### 3.9 Validation on Hardware

Each check belongs to the milestone that introduces the behavior and must pass on a DPU before that milestone merges.

- **N1.** With two VPCs on one DPU and stateless rules in both, no connection-tracking entry is created, with and without port translation elsewhere on the DPU.
- **N2.** With G5 in force, a DPU whose port translation is left out sends nothing untranslated.
- **N3.** On a DPU with a zone per VRF, two VPCs with the same prefix and the same instance address port-translate flows with identical 5-tuples at the same time. Each leaves with its own address and each reply reaches its own VPC.
- **N4.** A zone at its limit drops new flows of that VPC only. Existing flows of that VPC and new flows of another VPC continue, in hardware and in software forwarding.
- **N5.** A table at its limit, with zones shared, drops new flows and passes nothing untranslated.
- **N6.** After a GW DPU drops a VPC's gateway and reports the config, no connection-tracking entry translates to the gateway's address. A flow from another VPC with the same 5-tuple gets a new entry and leaves with its own gateway's address. The same holds after a VPC deletes a prefix and keeps its gateway.

### 3.10 Implementation Milestones

Each step is its own pull request and leaves the tree working on a site with no public pools.

1. This document.
2. A test that pins G1 for interfaces in two VPCs with one prefix.
3. Core: the GW slot rule of section 3.3 with its startup validation, and G2, G3 and G4 with the `NatGateway` handlers.
4. Core: G5 for GW and tray DPUs, and the gateway status of section 3.1.1. Agent: removing a dropped translation's entries before the report. Checks N1, N2, N5, N6.
5. After HBN provides zones per VRF: the later work of section 7. Checks N3, N4.
6. Only if open question 1 is closed without zones: the fallback of section 3.5, as its own design.

## 4. Technical Considerations

### 4.1 Security

- **Flows of two VPCs are confused on a shared DPU.** Section 2.1. v1 prevents it with G1 to G5 and the GW slot rule, and zones prevent it afterward.
- **One VPC fills a table that others share.** On a GW DPU in v1 this can happen. Distributed egress keeps a VPC's flows in the tables of its own trays. A per-VPC limit on the GW DPUs needs zones (section 3.6).
- **A VPC inherits a released VPC's translations.** A DPU removes the entries of a translation it drops before it reports, and the slot or link is freed only after that report (section 3.3).
- **An error names another tenant's VPC.** Refusals and status messages name only the caller's resources.
- **A check is passed because of a race or old state.** Writers share the `tenant_prefix_overlap` lock. G5 does not trust the writers and runs on every config.
- **Stateful security groups in overlapping VPCs.** No path today because of G1. Open question 5 asks for the zone behavior so that a later change to G1 does not open one.

### 4.2 Observability

Per gateway: `status.state` and `status.message`, which name the DPU that has no port translation for it and the reason (section 3.1.1). Per refusal: the gRPC status and a message with the caller's VPC. A failed startup validation is logged with the VPC that holds the GW slot.

### 4.3 Scale

- **GW DPUs in v1.** Every VPC with a GW object holds a slot on every GW DPU of its group, and none of them shares address space with another VPC. With prefix reuse common, most VPCs of such a site cannot use the GW DPUs for egress, which is the argument for the fix and against treating the GW slot rule as permanent.
- **Zones.** With the fix, one per VRF with translation on a DPU. OVS zone numbers are 16 bits wide, which is far above the number of VRFs on a DPU. Open question 1 asks which part of that range NICo may use.
- **Core.** The overlap test runs over the VPCs of one instance, or over the VPCs with a gateway on the GW DPUs, which the number of internet slots bounds. It runs under a lock the same writers already take.

### 4.4 Acceptance Criteria

1. An instance with interfaces in two VPCs that share a prefix is refused, with the overlap gate on and off.
2. A VPC that shares address space with another VPC is refused a gateway with an `address`, a public IP placed on the GW DPUs and an interconnect attachment, and the refusal leaves no gateway and no slot behind.
3. A prefix that would make a VPC with a GW slot share address space with another VPC is refused, whichever of the two VPCs asks.
4. A DPU whose stored state has two overlapping VPCs with port translation renders no port translation for them, keeps their stateless rules, and their gateways read `error` with the reason. When the overlap is removed the gateways read `ready` again.
5. A new gateway without an `address` is refused for a VPC whose instance also has an interface in an overlapping VPC.
6. Core does not start while a VPC with a GW slot shares address space with another VPC.
7. Sites without public pools behave as before.
8. An interconnect attachment whose remote prefix overlaps a stored VPC prefix is refused, and so is a VPC prefix that overlaps a remote prefix.
9. After a VPC's gateway is deleted and its slot freed, or after a VPC deletes a prefix and keeps its gateway, a VPC that takes the same prefix and a slot on the same GW DPU leaves with its own gateway's address, including for a 5-tuple the first VPC used.

## 5. Alternatives Considered

| Candidate | Fixes tray DPU | Fixes GW DPU | Per-VPC cap | Needs that does not exist today |
|---|---|---|---|---|
| (a) Zone per VRF in HBN. Chosen. | Yes | Yes | Yes, OVS zone limit | HBN: a zone per VRF, derived or configurable. HBN: a way to set and read zone limits. |
| (b) A translation function chained in front of HBN through DPF | Yes | Yes | Depends on the function | DPF: a chain that puts a service between a physical port and HBN's uplink. A supported translation service that separates state per VLAN. More scalable functions in the flavor. |
| (c) Move port translation for overlapping VPCs to the GW DPUs | Moves it | No | No | Nothing new, and it fixes nothing by itself. |
| (d) Translate twice through a unique intermediate range | Not needed there | Yes | No | Leaf: a second VRF and VLAN list. HBN: translation between two uplink sub-interfaces, to confirm. |

**(a) Zone per VRF.** Section 3.4. The risk is the dependency: NICo cannot schedule it. The guard rails are complete without it, so isolation holds while the answer is outstanding.

**(b) A translation function in front of HBN.** DPF can chain services, and NICo's flavor already defines the chain from `p0` to HBN's `p0_if`. A function placed between them would see each VPC's internet-link traffic with that VPC's VLAN tag and could keep one table or namespace per VLAN, with HBN doing no stateful translation at all. Whether DPF can build that chain is open question 7. It is not chosen because:

- Every underlay packet of the DPU, VXLAN included, would cross the function, so it must be transparent and offloaded for traffic it has no interest in.
- It is a second datapath to size, upgrade and observe, for a function HBN already has.
- NICo deploys no such service today. The extra services it knows are the BF4 Astra ones, and tenant extension services attach behind HBN through service-VPC slots, where they cannot see the uplink.
- This design assumes a flavor change of this kind means reprovisioning DPUs (open question 7).
- HBN finds its uplinks through the `hbn_uplink` marking on the port it is chained to. Whether that still holds with a service in between is part of open question 7.

**(c) Port translation on the GW DPUs.** This is the `NatGateway` with an `address`. Each VPC does arrive in its own VRF and leave on its own internet slot with its own address. The collision remains, because the connection-tracking lookup is keyed on the packet's 5-tuple in the shared zone and the VRF plays no part in it. Moving translation to the GW DPUs also puts every tenant in one table, which makes the session-limit problem worse. It serves a shared address and does nothing for overlap.

**(d) Translate twice.** Section 3.5. It is the best option that needs nothing new from HBN, if open question 3 is answered with yes, and it has a side benefit in taking the VPC's routing instance off the GW DPUs. It is kept as the fallback and not chosen first because it adds a leaf VRF, an address pool and a hop to work around something a zone removes, and it still leaves the GW DPU's table shared.

**Refuse overlap permanently.** The guard rails as the final answer. On a site that enables prefix reuse, the VPCs that share a prefix would never get a shared egress address, a GW-placed public IP or an interconnect attachment.

**Narrow the checks to instance addresses.** Section 3.1. Fewer refusals, but the answer would change with every address allocation, and tenants choose their own addresses.

**Cap sessions in Core.** Core does not see flows. Any cap it enforced would be a cap on objects, which does not bound flows.

## 6. Relationship to Other Work

- **VPC public IPs and internet egress.** Sections 1.3.1 and 2.2 here and G1, G2 and G5 expand that design's overlap constraint. N1 to N5 here extend its validation list.
- **VPC load balancing and NAT gateway.** G3, G4, G5 and the GW slot rule of section 3.3 expand the overlap rules there. Listener rules stay stateless.
- **VPC interconnect.** An attachment takes an interconnect slot on every GW DPU of its VPC's group, so the GW slot rule of section 3.3 applies to it.
- **Tenant prefix overlap checks.** Used as they are. This design adds callers of the same lock and the same overlap test, adds the GW slot check to the startup validation, and asks one question about internet links (open question 4).
- **VPC service endpoints.** Uses stateless rules only, on service links, so no guard rail here applies to it (section 3.7).
- **[#2446](https://github.com/dsx-ai-factory/infra-controller/issues/2446).** Overlapping tenant address space across isolated VPCs. Its scope leaves internet ingress and egress for those VPCs to NAT the operator provides. This design covers what has to hold when NICo's own DPUs do that port translation, using the tenant prefix overlap checks above.

## 7. Later Work

Not part of v1:

- G2 and G5 for the VPCs of service-VPC interfaces, and a check on the service-VPC attach path.
- A capability the agent reports when HBN separates VRFs in connection tracking, and lifting G2 to G5 and the GW slot rule on DPUs that report it.
- A zone number per VPC in the DPU's network config, if HBN takes the zone from NVUE.
- A per-VPC session limit, with a site default and a provider override, applied to the VPC's zone.
- Session numbers on the gateway status: limit, use, and whether the VPC is at its limit.
- The DPU's table use and limit in the agent's report, per-DPU metrics, and an alarm when a GW DPU's table passes a configured share.
- Metrics for refusals and for gateways in `error`, by check.
- Counting a deleted gateway against G3 until the GW DPUs dropped it.
- G3 and the GW slot rule per GW group. Two VPCs only collide on a GW DPU that carries both, so the test could cover the VPC's group, with group placement keeping overlapping VPCs on different groups.

## 8. Open Questions

Questions 1 to 3, 5 and 8 are for HBN maintainers and question 7 is for DPF maintainers.

1. **Zone per VRF.** Can HBN assign a connection-tracking zone per VRF for translated flows? If so, is it derived by HBN or set through NVUE, and from which release? If it is set through NVUE, what is the range of zone numbers NICo may use? Do flows in the shared zone reset when a DPU moves to zones per VRF? Is there any supported way to add connection-tracking flows beside HBN's own pipeline?
2. **Zone limits and counters.** Does HBN's datapath honor OVS zone limits for flows offloaded to hardware as well as flows in software? Should NICo set them with `ovs-appctl` inside the HBN container or through NVUE, and do they survive an HBN restart? Is there a per-zone or per-table counter of new flows dropped at the limit, and how should the agent read the table's limit and current use?
3. **Fallback datapath.** Does HBN translate traffic that enters on one uplink sub-interface and leaves on another in the same VRF? Section 3.5 depends on it.
4. **Prefix reuse and GW DPUs.** Should a tray internet link leave a VPC eligible for tenant prefix overlap, as proposed, and should a slot on the GW DPUs disqualify it, as proposed?
5. **Stateful security groups.** Do reflexive ACL entries use the same zone as translation, and are they per VRF? Do they count against the same table limit?
6. **Prefix or address.** Is refusing on prefixes acceptable for v1, or should G2 to G4 compare the addresses that are translated?
7. **Service chaining.** Can a DPUServiceChain place a service between a physical port and HBN's uplink interface and keep the `hbn_uplink` marking valid? Does adding such a service to the flavor mean reprovisioning DPUs? The answers close candidate (b). The design does not plan to use it.
8. **Removing a VPC's entries.** When a translation rule is removed through NVUE, does HBN remove the connection-tracking entries it created? If not, can the agent remove the entries whose translated address is a given address, and among them those whose original source is in a given prefix, for flows in hardware as well as in software?
