# VPC Interconnect

## Software Design Document

Revision history: 0.1 (2026-12-10), first draft. 0.2 (2026-12-11), provider rules now match [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840), the DPU observation carries its own version, routing overrides are covered, and fixes from review. 0.3 (2026-12-20), the peer session terminates on the site's edge DPUs over operator-provisioned slots, the lifecycle is the one all edge objects share, and ports, the provider contract and the session options move to later work. 0.4 (2026-12-21), a site can give each VPC an edge route target, so a peered VPC no longer learns what the edge DPUs export, and the open question on peered VPCs is replaced. 0.5 (2026-12-21), edge DPUs form groups, a VPC lives on one group, and `edge_max_vpcs_per_dpu` bounds the VPCs on an edge DPU. 0.6 (2026-12-22), after review: edge config versions never repeat, an edge DPU that leaves is waited for until it reports or is fenced, a new edge DPU takes slots for its group's VPCs, a group change is refused while a DPU holds slots, and the edge ASN is a two-byte ASN reserved for edge route targets. 0.7 (2026-12-22), one edge DPU of a group is preferred for each VPC's internet slot and the others are standby, while every edge DPU stays active for interconnect attachments. 0.8 (2026-12-23), edge groups and placement land once, with the public IP design's milestone 4, and a site with edge DPUs runs its admin network on FNN so every DPU renders the FNN template.

Statements about current behavior describe `main` at commit `348bb003924d4dca35755f9477054b05b220c8eb`.

Requirement: [#10318](https://github.com/dsx-ai-factory/infra-controller/issues/10318), split out of [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).

## Summary

- An `InterconnectAttachment` connects one VPC to a customer's router, such as an office or an on-premises datacenter, with eBGP. The session terminates on the edge DPUs of the VPC's edge group, in the VPC's own routing instance.
- The operator provisions interconnect slots on each edge DPU in site configuration. A slot is a VLAN sub-interface on a DPU uplink with an address pair. Core assigns an attachment one free slot on every edge DPU of its VPC's group and reports the slots in the attachment's status, so the customer can configure the far end.
- Edge DPUs with the same `group` back each other up, and a VPC lives on one group. An edge DPU carries at most `edge_max_vpcs_per_dpu` VPCs, 20 by default. A site grows by adding a group.
- The request carries the VPC, the peer ASN and the prefixes the peer may announce. Core vets the prefixes like VPC address space: private, and overlapping nothing in use at the site. The edge DPU accepts only those prefixes from the peer and tells the peer only the VPC's prefixes.
- Routes learned from the peer enter EVPN under the VPC's own route target, which the VPC's other DPUs already import. A site can set `[edge_route_target]` to give every VPC a second target for what the edge DPUs export. The VPC's other DPUs then get one more import, and a VPC peered with the attachment's VPC no longer learns the peer's routes.
- An attachment is `ready` when every edge DPU that holds a slot for it reports the BGP session established. A deleted attachment keeps its slots until every one of those DPUs dropped it.
- Everything is additive. A site with no edge DPU refuses attachments and sees no other change.

## 1. Introduction

An FNN VPC can reach other NICo VPCs through peering and shared services through route targets. A tenant has no way to ask NICo to connect a VPC to its own network. [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) lists this as one of the missing edge services, and maintainers suggested starting with it because it stands on its own.

A site can already do this by hand. The network team builds a VRF on the border routers and peers it with the customer's router, and the operator gives the VPC a routing profile that imports the VRF's route target. Nothing in NICo knows the connection exists. NICo cannot check the prefixes the customer announces, cannot show the tenant whether the session is up, and cannot clean anything up when the VPC is deleted.

This design makes the connection a NICo object and terminates it on devices NICo already renders: the edge DPUs, which carry the other VPC edge services too. Edge DPUs form groups, typically pairs, and a VPC lives on one group. Core knows which edge DPUs hold a slot for an attachment, sends them the session to render, reads the BGP state they report, and can tell when every one of them dropped a deleted attachment.

### 1.1 Purpose

1. Operator-provisioned interconnect slots on the edge DPUs: sub-interfaces toward interconnect routers, listed in site configuration.
2. An `InterconnectAttachment`: one eBGP peering between one VPC's routing instance and the customer's router, over one slot on each edge DPU of the VPC's group.
3. Vetting of the peer ASN and of the prefixes the peer may announce.
4. The edge DPU side: the slot interface, the BGP neighbor and its filters, rendered in the VPC's routing instance.
5. A lifecycle driven by what the edge DPUs report, shared with the other edge objects.

With no `[[edge_dpus]]` configured, attachments are refused and nothing else changes.

### 1.2 Definitions

- **Edge DPU.** A DPU named in `[[edge_dpus]]` that carries VPC edge services: public IPs, NAT gateways, routable prefixes and interconnects. It hosts no tenant.
- **Edge group.** The edge DPUs that share a `group` name in `[[edge_dpus]]`, typically two. They back each other up. A VPC with an edge service lives on one group: all its slots are on that group's edge DPUs, and only they render it.
- **Interconnect slot.** One sub-interface on an edge DPU uplink, with a VLAN, the DPU's address and the far end's address. The operator provisions it once, with a matching sub-interface on the far end. The far end is the eBGP peer.
- **Attachment.** One VPC peered with the customer's router. It holds one interconnect slot on every edge DPU of its VPC's group, and each slot carries its own BGP session.
- **Edge VPC.** A VPC as an edge DPU carries it: a routing instance with the VPC's L3 VNI. It imports and exports the VPC's own route target, `<datacenter_asn>:<vni>`. At a site with `[edge_route_target]` it also imports the VPC's edge route target and can export under it in place of the VPC's own target (section 3.3).
- **Edge route target.** `<edge_route_target.asn>:<vni>`, a second route target per VPC for the routes the edge DPUs export. It exists only at a site that sets `[edge_route_target]`.
- **Remote prefixes.** The prefixes the peer may announce, declared when the attachment is created.

### 1.3 Scope

In scope for v1:

- IPv4 eBGP between the customer's router and each edge DPU of the VPC's group, over an 802.1Q VLAN sub-interface.
- One attachment connects one VPC. A VPC can have several attachments, each with its own slots.
- Vetting of the peer ASN and the remote prefixes, and an inbound filter on the edge DPU that holds exactly the vetted prefixes.
- Status: a state, a message with the reason, and the assigned slots.

Out of scope for v1: IPv6 (open question 3), VPN tunnels over the internet, layer-2 extension, MACsec, a default route from the customer (open question 2), and the items in section 8.

#### 1.3.1 Assumptions, Constraints, Dependencies

- The site has at least one edge DPU in `[[edge_dpus]]`. An edge DPU that hosts an instance renders no edge VPCs.
- The site runs its admin network on FNN (`fnn.admin_vpc.enabled`). An edge DPU's host runs no instance, so the DPU renders the admin network, and its edge VPCs are added to that FNN rendering. Every DPU that carries an FNN VPC then renders one template. Core refuses to start with `[[edge_dpus]]` while admin FNN is off.
- The operator provisions every interconnect slot and its far end before an attachment can use it. Cross-connect orders and letters of authorization stay outside NICo.
- `[[edge_dpus]]` cannot be combined with `site_global_vpc_vni`. An edge DPU keeps its VPCs apart by VNI, and Core refuses to start with both set.
- A VPC that shares address space with another VPC cannot use the edge DPUs (section 3.6).

## 2. System Architecture

### 2.1 Where Each Edge Service Lives

This document covers the interconnect slots of the edge DPUs. The internet slots belong to the sibling public IP and NAT gateway designs.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 240}}}%%
flowchart TB
    hosts["Tenant hosts<br/>bastion-1, db-1, web-1 to web-3"]
    dpu["Each host's own DPU<br/>VPC routing instance"]
    edge["Edge DPUs of the VPC's group<br/>one routing instance per VPC<br/>with an edge service"]
    border["Border routers"]
    office["Customer router"]
    inet(("Internet"))
    hosts --> dpu
    dpu <-->|"EVPN"| edge
    edge -->|"internet slots"| border
    border --> inet
    edge <-->|"interconnect slots, eBGP"| office
    classDef focus stroke-width:3px
    class edge focus
```

### 2.2 Today and With This Design

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 190}}}%%
flowchart TB
    subgraph today["Today"]
        t1["Network team builds a border VRF by hand, picks a route target"] --> t2["Border pair"]
        t3["Operator adds that target to a routing profile"] --> t4["DPUs of VPC prod"]
        t2 <-->|"EVPN, target chosen by hand"| t4
    end
    subgraph proposed["With this design"]
        p1["Attachment is created"] --> p2["NICo Core vets it, assigns slots on the VPC's edge group"]
        p2 -->|"edge config"| p3["Edge DPUs"]
        p3 -->|"BGP state per attachment"| p2
        p3 <-->|"EVPN, targets derived by Core"| p4["DPUs of VPC prod"]
    end
    t4 ~~~ p1
```

Today the connection exists only in the border's configuration and in a routing profile, and the two are kept in step by people. With this design one object holds the peer ASN and the prefixes the peer may announce. Core vets them, the edge DPUs render the session, and the attachment's status shows whether it is up.

### 2.3 The Running Example

The edge-service designs use one tenant, `acme`:

- VPC `prod`, prefix `10.20.0.0/16`, VNI 2024501. VPC `analytics`, `10.30.0.0/16`, VNI 2024502, is peered with it. The site's `datacenter_asn` is 64512.
- The site sets `[edge_route_target]` with `asn = 65000` and `export = true`, so prod's edge route target is `65000:2024501`.
- acme's office network is `172.16.0.0/16` behind AS 65010.
- The site has two edge DPUs, `edge-a` and `edge-b`, in one edge group, `a`. Machine IDs are shortened to these names in the examples. Each has an interconnect slot on VLAN 812 of uplink `p0_if`: `100.64.250.2/30` toward `100.64.250.1` on `edge-a`, and `100.64.250.6/30` toward `100.64.250.5` on `edge-b`.
- The attachment `acme-office` peers `prod` with the office router over those two slots.

### 2.4 Routes

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    cust["acme's office router<br/>AS 65010, 172.16.0.0/16"]
    subgraph fabric["EVPN fabric"]
        vrf["Edge DPUs, routing instance vpc_2024501<br/>import 64512:2024501 and 65000:2024501<br/>export 65000:2024501"]
        dpuA["DPUs of VPC prod<br/>VNI 2024501<br/>import 64512:2024501<br/>and 65000:2024501"]
        dpuB["DPUs of VPC analytics<br/>import 64512:2024501"]
    end
    cust -->|"announces 172.16.0.0/16"| vrf
    vrf -->|"advertises 10.20.0.0/16<br/>and longer prefixes inside it"| cust
    vrf -->|"172.16.0.0/16<br/>RT 65000:2024501"| dpuA
    dpuA -->|"prod's routes<br/>RT 64512:2024501"| vrf
    dpuA -->|"prod's routes<br/>RT 64512:2024501"| dpuB
```

- Each edge DPU carries `prod` as a routing instance with prod's L3 VNI. It imports prod's own target `64512:2024501` and prod's edge route target `65000:2024501`, and it exports under `65000:2024501`. Routing profile targets, the common internal target and the site's additional imports are left out of an edge VPC.
- The edge DPU accepts from the office router only prefixes inside `172.16.0.0/16`, tags them, and exports the tagged routes to EVPN under prod's edge route target. prod's DPUs import that target because `prod` holds a slot on the edge DPUs.
- Toward the office router, the edge DPU advertises prod's prefixes and longer prefixes inside them. It advertises nothing else.
- A VPC peered with `prod` imports prod's own target and never the edge route target. `analytics` learns `10.20.0.0/16` from prod's DPUs and does not learn `172.16.0.0/16`.
- At a site without `[edge_route_target]` the edge DPUs export under prod's own target, and `analytics` learns `172.16.0.0/16` too. The office router is told only prod's prefixes and has no route back to `analytics` (section 3.3).

### 2.5 Component Breakdown

- **Model and API.** `InterconnectAttachment` in `api-model`, `api-db` and `forge.proto`, with RBAC entries and admin-cli commands, in the shape of the other VPC edge objects.
- **Slots.** `interconnect_slots` and `group` under each `[[edge_dpus]]` entry in site configuration, and the site setting `edge_max_vpcs_per_dpu`. The `edge_slot_assignments` table records which attachment holds which slot. Slot details stay in configuration. Each assignment also records the group it was taken in, and a VPC's group is read from its assignments.
- **Vetting.** The peer ASN is checked against the site's own ASNs. Remote prefixes are checked against the site's address space under the `tenant_prefix_overlap` lock that VPC prefix writers take.
- **Edge config.** Core sends each edge DPU its `EdgeVpc` rows in the managed host network config, with one `EdgeInterconnect` per attachment, and an `edge_config_version` that identifies them. Each `EdgeVpc` carries the VPC's edge route target when the site configures one.
- **Report.** The agent reports the edge config version it applied and one `EdgeObjectStatus` per attachment, taken from the BGP session state.
- **Lifecycle.** One controller pattern serves all six edge object kinds: public IP, NAT gateway, load balancer, interconnect attachment, endpoint service and endpoint. Each kind supplies its table and which DPUs render an object.

## 3. Detailed Design

### 3.1 Edge DPUs and Interconnect Slots

The operator lists the edge DPUs and their slots in site configuration:

```toml
edge_max_vpcs_per_dpu = 20   # default

[[edge_dpus]]
dpu_machine_id = "<machine ID of edge-a>"
group = "a"
interconnect_slots = [
  { uplink = "p0_if", vlan_id = 812, address = "100.64.250.2/30", gateway = "100.64.250.1" },
]

[[edge_dpus]]
dpu_machine_id = "<machine ID of edge-b>"
group = "a"
interconnect_slots = [
  { uplink = "p0_if", vlan_id = 812, address = "100.64.250.6/30", gateway = "100.64.250.5" },
]
```

- `group` names the edge group the DPU belongs to. It is optional and defaults to `default`. A name is 1 to 32 letters, digits, `-` or `_`, and Core refuses to start with any other.
- `uplink` is the DPU uplink the sub-interface is built on.
- `vlan_id` is from 1 to 4094. A VLAN is used once per uplink on one edge DPU, across internet and interconnect slots.
- `address` is the edge DPU's side of the slot, in CIDR notation.
- `gateway` is the far end of the slot and the eBGP peer. It lies inside `address`'s subnet and differs from the DPU's address.

The same entry holds `internet_slots`, `internet_routes` and `border_asn` for the internet-facing edge services. An attachment uses none of them, except that its peer ASN cannot equal a `border_asn`.

An attachment takes one interconnect slot on every edge DPU of its VPC's group, so the number of slots on the edge DPU with the fewest bounds the number of attachments in that group.

#### 3.1.1 Edge Groups

Edge DPUs with the same `group` back each other up. A group is typically two edge DPUs. A VPC with an edge service lives on exactly one group: its interconnect slots and its internet slot are all on that group's edge DPUs, and only they render it.

**Preferred and standby.** The edge DPUs of a group do not share the work the same way for every service. Interconnect routes need no connection state, so every edge DPU of the group carries an attachment's traffic at the same time. A NAT gateway with an address keeps connection state on one edge DPU, so for a VPC's internet slot one edge DPU of the group is preferred and the others are standby. Core orders the group's edge DPUs per VPC by a hash of the VPC id and the DPU id, and across many VPCs each edge DPU is preferred for about the same share. A standby still renders the VPC's gateways, with the same addresses and rules. It exports the internet slot's routes, and announces the gateway addresses to the border, with its own ASN prepended `edge_standby_prepend` times (1 to 10, default 5), so the VPC's other DPUs and the border use it only when the preferred one is gone. Section 3.11 of the load balancing and NAT gateway design (`vpc-load-balancer.md`) has the details.

**Placement.** Core chooses the group when the VPC takes its first edge slot, internet or interconnect. It considers the groups where every edge DPU carries fewer than `edge_max_vpcs_per_dpu` VPCs and has a free slot of the kind needed, and takes the one with the fewest VPCs. Among equals it takes the first by name. The VPC stays on that group until its last edge slot is released, and every later edge object of the VPC takes its slots there. A VPC is never spread over two groups. The VPC does not store its group. Each slot assignment records the group it was taken in, and the VPC's group is the one on its assignments.

**The cap.** `edge_max_vpcs_per_dpu` is a site setting from 1 to 1000, and Core refuses to start with a value outside that range. It bounds the routing instances one edge DPU carries. The default of 20 matches the number of routing instances the DPU software is validated for. A site whose DPU software is validated for more raises it.

**Refusal.** When every group has an edge DPU at the cap, a create that needs a VPC's first edge slot is refused with `RESOURCE_EXHAUSTED`, and the message says an edge group must be added. When a group has room for the VPC but one of its edge DPUs has no free slot of the kind needed, the create is refused with `FAILED_PRECONDITION` and the message `edge DPU <id> has no free interconnect slot`. A VPC that already lives on a group gets the same `FAILED_PRECONDITION` when that group runs out of slots.

**Growth.** The operator adds a group: two more edge DPUs with their slots. New VPCs go to it because it has the fewest. Existing VPCs do not move.

**Example.** A site has groups `a` and `b` of two edge DPUs each and `edge_max_vpcs_per_dpu = 20`. The first VPC that takes an edge service goes to `a`, the second to `b`, the third to `a`, and so on. The site carries 40 VPCs with edge services. The create for the 41st is refused with `RESOURCE_EXHAUSTED` until the operator adds group `c`.

**One group.** A site that sets no `group` has one group, `default`. Every edge DPU then carries every VPC with an edge service, up to the cap.

**Joining.** When Core starts, an edge DPU takes a slot for every edge object of the VPCs already on its group, the same way a create takes one. An edge DPU added to group `a` therefore carries every VPC of `a` from its first edge config, and each attachment of those VPCs lists a slot on it. Core refuses to start when the DPU lacks the free slots, and names the DPU and the number missing. The attachment reads `pending`, `DPU edge-c: BGP active`, until the customer configures the session on the new slot. The new DPU also enters the order of every VPC of the group, and it is the preferred edge DPU for the VPCs where its hash comes first.

**Leaving.** An edge DPU leaves when it is removed from `[[edge_dpus]]` or its machine leaves the site. Core sends it no edge rows from then on, and it no longer counts for placement or for an attachment's readiness. It keeps its slot assignments until it reports an applied edge config without them, or until the operator records it as fenced (section 3.7). A deleted attachment with a slot on it stays `deleting` until then, and its VPC cannot be deleted, so no VNI is reused while the DPU may still render it.

**Changing group.** Core refuses to start when an edge DPU's configured `group` differs from the group on the slot assignments it holds, and names the DPU. The operator moves an edge DPU by removing it, waiting until it has left, and adding it back under the new group.

### 3.2 Attachments

An attachment is created with the VPC, the peer ASN and the remote prefixes:

```text
nico-admin-cli interconnect-attachment create \
  --vpc 9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10 \
  --peer-asn 65010 \
  --remote-prefix 172.16.0.0/16 \
  --name acme-office
```

The command sends an `InterconnectAttachmentCreationRequest`:

```json
{
  "vpc_id": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
  "peer_asn": 65010,
  "remote_prefixes": ["172.16.0.0/16"],
  "metadata": { "name": "acme-office" }
}
```

Core vets the request (section 3.6). In one transaction it takes the `tenant_prefix_overlap` lock, checks the remote prefixes against stored address space, inserts the attachment as `pending`, and assigns it the lowest free interconnect slot on every edge DPU of the VPC's group. A VPC that holds no edge slot yet is placed on a group first (section 3.1.1). If an edge DPU of the group has no free slot, or no group has room for the VPC, the create fails and leaves nothing behind. The response carries the slots:

```json
{
  "id": "7c41e2a0-5d3b-4f6a-8e21-0b9c4d7f1a52",
  "config": {
    "vpc_id": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
    "peer_asn": 65010,
    "remote_prefixes": ["172.16.0.0/16"]
  },
  "status": {
    "state": "INTERCONNECT_ATTACHMENT_STATE_PENDING",
    "slots": [
      { "edge_dpu_machine_id": "edge-a", "vlan_id": 812,
        "local_address": "100.64.250.2/30", "peer_address": "100.64.250.1" },
      { "edge_dpu_machine_id": "edge-b", "vlan_id": 812,
        "local_address": "100.64.250.6/30", "peer_address": "100.64.250.5" }
    ]
  },
  "metadata": { "name": "acme-office" }
}
```

Each slot tells the customer what to configure on its router: the VLAN, `peer_address` as the router's own address, and the host address of `local_address` as its BGP neighbor. The customer configures two sessions, one per edge DPU of the group.

An attachment has no update. The VPC, the peer ASN and the remote prefixes are fixed, and changing one means a new attachment. A second attachment in the same VPC may repeat the first one's remote prefixes, for a redundant peer.

### 3.3 Routes and Route Targets

An attachment adds no VNI of its own, and the request carries no route target. Core derives every target from site configuration and the VPC's L3 VNI. Which target the peer's routes travel under is a site setting:

```toml
[edge_route_target]
asn = 65000      # administrator half; the number half is the VPC's L3 VNI
export = false   # default
```

The section is optional. With it, every VPC has an edge route target, `<edge_route_target.asn>:<vni>`. For `acme-office`, with `export = true`:

- Each edge DPU renders `prod` as routing instance `vpc_2024501` with L3 VNI 2024501. It imports `64512:2024501` and `65000:2024501`, so the edge DPUs keep learning prod's own prefixes and each other's edge routes. It exports to `65000:2024501` in place of `64512:2024501`.
- Routes accepted from the office router get tag 65103. The edge DPU's export policy toward EVPN permits that tag, so the routes leave under `65000:2024501`.
- Every other DPU that carries `prod` imports `65000:2024501` next to the targets it already imports. Core appends the edge route target to the route-target imports it sends for the VPC's routing profile. It does so only for an FNN VPC that holds a slot on edge DPUs.
- A peered VPC never imports an edge route target. Peering imports the other VPC's own target only. `analytics` learns prod's own prefixes, which prod's DPUs export under `64512:2024501`, and nothing the edge DPUs add: no remote prefix and no route of an internet slot.

**Turning it on.** `export` is a second step, so that every DPU of a VPC has the import before the edge DPUs change their export:

1. The operator adds the section with `export = false`. The edge DPUs and the VPC's other DPUs gain the import, and the edge DPUs still export under the VPC's own target.
2. The operator waits until the VPC's other DPUs have applied the new network config.
3. The operator sets `export = true`. The edge DPUs now export under the edge route target.

A DPU that still lacks the import when step 3 happens loses the edge's routes until it applies the new config. Core does not yet report when every DPU has the import (section 8).

**Startup check.** Core refuses to start when `asn` is 0, 23456, above 65534, or the datacenter ASN. A route target with a four-byte ASN has room for a 16-bit number only, and VPC VNIs are larger, so the edge ASN is a two-byte one. An edge route target can therefore never equal the own target of any VPC.

**Reserved for the edge.** No other target may use the edge `asn`. Core refuses to start when a routing profile or `fnn.additional_route_target_imports` names a target under it, in imports or exports, and when a stored VPC override does. A VPC override that names one is refused with `INVALID_ARGUMENT`. Without this, a VPC could import `65000:2024501` and learn what prod's peers announce, without peering with `prod`.

**Without the section.** The edge VPC imports and exports only the VPC's own target, `64512:2024501` for `prod`, and no other DPU of the VPC changes its configuration. VPC peering imports the other VPC's whole target, so a peered VPC then learns everything the edge DPUs export: the routes an interconnect peer announces and the routes of the internet slot, such as a default route.

Remote prefixes are vetted like VPC address space under either setting (section 3.6): no two VPCs at the site may hold the same remote prefix, and none may overlap a VPC prefix or a site prefix.

### 3.4 On the Edge DPUs

Core sends an edge DPU one `EdgeVpc` per VPC that holds a slot on it, which are VPCs of its group only. A change to a VPC in one group changes neither the rows nor the `edge_config_version` of an edge DPU in another group. The attachment's part is the `interconnects` list:

```protobuf
message EdgeVpc {
  string vpc_id = 1;
  uint32 vni = 2;
  // Every IPv4 prefix of the VPC: what interconnect peers are told.
  repeated string vpc_prefixes = 3;
  // ...fields of the internet slot...
  // One slot each; the slot's gateway is the eBGP peer.
  repeated EdgeInterconnect interconnects = 8;
  // Set when the site has [edge_route_target]: imported next to
  // the VPC's own target.
  optional common.RouteTarget edge_route_target = 9;
  // Export under edge_route_target in place of the VPC's own target.
  bool edge_route_target_export = 10;
}

message EdgeInterconnect {
  string id = 1;
  EdgeSlotConfig slot = 2;      // uplink, vlan_id, address, gateway
  uint32 peer_asn = 3;
  // The remote prefixes Core vetted. The DPU accepts only these,
  // and longer prefixes inside them, from the peer.
  repeated string accepted_prefixes = 4;
}
```

The managed host network config also carries `edge_config_version`. Core keeps a number and a digest of the rows for each edge DPU. Each time Core builds the DPU's config and the digest differs, it stores the new digest and raises the number, so a version is never sent twice, even when the rows return to an earlier state. A deleted attachment is left out of the rows from the moment of the delete. The delete and the build both lock the DPU's version, so a version built before the delete is always lower than one built after it.

The agent reports back in `DpuNetworkStatus`: `applied_edge_config_version`, and in `edge_objects` one `EdgeObjectStatus` per attachment it renders. It reads the BGP neighbors of the VPC's routing instance and reports:

- `EDGE_OBJECT_STATE_READY` with message `BGP established` when the session to the slot's gateway is established.
- `EDGE_OBJECT_STATE_PENDING` with the session state, such as `BGP active`, in every other state. The message is `no BGP session yet` when the neighbor is not present and `BGP state unknown` when the state could not be read.

Core ignores a report whose `applied_edge_config_version` is no longer the DPU's current edge config version.

### 3.5 What the Edge DPU Renders

For `acme-office`, `edge-a` renders the following in NVUE. The fragment is abridged to the attachment's parts.

```yaml
interface:
  p0_if.812:
    type: sub
    base-interface: p0_if
    vlan: 812
    ip:
      address:
        100.64.250.2/30: {}
      vrf: vpc_2024501
router:
  policy:
    prefix-list:
      EDGE_VPC_PREFIX_LIST_2024501:      # permit 10.20.0.0/16 up to /32, deny the rest
      EDGE_PEER_2024501_1_IN:            # permit 172.16.0.0/16 up to /32, deny the rest
    route-map:
      edge_to_peer_2024501:              # permit EDGE_VPC_PREFIX_LIST_2024501, deny the rest
      edge_from_peer_2024501_1:
        rule:
          '10': # deny a default route
          '20': # deny EDGE_VPC_PREFIX_LIST_2024501
          '30': # permit EDGE_PEER_2024501_1_IN, set tag 65103, remove communities
          '65535': # deny the rest
      dpu_to_evpn:
        rule:
          '8':  # permit tag 65103
vrf:
  vpc_2024501:
    evpn:
      vni:
        '2024501': {}
    router:
      bgp:
        neighbor:
          100.64.250.1:
            type: numbered
            remote-as: 65010
            address-family:
              ipv4-unicast:
                enable: on
                policy:
                  inbound:
                    route-map: edge_from_peer_2024501_1
                  outbound:
                    route-map: edge_to_peer_2024501
        route-export:
          to-evpn:
            route-target:
              65000:2024501: {}
        route-import:
          from-evpn:
            route-target:
              64512:2024501: {}
              65000:2024501: {}
              auto: {}
```

`edge-b` renders the same with `100.64.250.6/30` and neighbor `100.64.250.5`. With `export = false` the export target is `64512:2024501`. Without `[edge_route_target]` the import list also loses `65000:2024501`.

The inbound route map drops a default route and anything inside the VPC's own prefixes before it looks at the accepted list, and it removes communities and large communities from what it accepts. No NAT or ACL applies on an interconnect slot: traffic between the VPC and the peer is routed untranslated. The edge DPU peers with its own ASN, the one it uses in the fabric.

When a VPC prefix is added or removed, the `EdgeVpc` rows and their version change on the edge DPUs of the VPC's group, and those DPUs render the new prefix list.

### 3.6 Vetting

Core refuses an attachment when:

1. The site has no edge DPU. The error is `FAILED_PRECONDITION`.
2. The peer ASN is reserved: 0, 23456, 65535 or 4294967295.
3. The peer ASN is one of the site's own: the `border_asn` of an edge DPU, the datacenter ASN or the site ASN. Peering with one of those would turn the session internal or loop routes.
4. The remote prefix list is empty or has more than 64 entries. Exact duplicates in the request are dropped first.
5. A remote prefix is IPv6, is not in canonical CIDR form, or has a length outside /8 through /32.
6. A remote prefix lies outside `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16` and `100.64.0.0/10`. The interconnect carries only private remote space.
7. A remote prefix overlaps a configured deny prefix or site fabric prefix.
8. A remote prefix overlaps stored address space: a VPC prefix or network segment prefix of any VPC, a site prefix, or a remote prefix of an attachment in another VPC. Attachments that are being deleted still count.
9. The VPC does not exist, or it shares address space with another VPC. An edge DPU carries every VPC that holds a slot on it and takes routes from interconnect peers, so a VPC with a reused prefix gets no slot.
10. The VPC holds no edge slot yet and every edge group is at `edge_max_vpcs_per_dpu`. The error is `RESOURCE_EXHAUSTED` and says an edge group must be added.
11. An edge DPU of the VPC's group has no free interconnect slot. The error is `FAILED_PRECONDITION` and names the DPU.

The overlap error names the conflicting space only when it belongs to the attachment's own VPC. Any other conflict reads `overlaps address space already in use at the site`, because that space may belong to another tenant.

The check in point 8 and the insert run in one transaction under the `tenant_prefix_overlap` lock, so a VPC prefix or attachment created at the same moment cannot slip between them. The reverse checks hold too:

- `CreateVpcPrefix` refuses a prefix that overlaps a remote prefix of any attachment.
- `CreateVpcPrefix` refuses a prefix that duplicates another VPC's address space while either VPC holds an edge slot.
- Core refuses to start when stored state has a VPC that holds an edge slot and shares address space with another VPC.

On the edge DPU, the inbound prefix list holds exactly the vetted remote prefixes and the outbound list holds only the VPC's prefixes. A remote prefix shorter than /8 is refused and the inbound route map denies a default route, so a peer cannot attract the VPC's default traffic.

### 3.7 Lifecycle

An attachment has four states: `pending`, `ready`, `error` and `deleting`. Its status always carries the state, and a message with the reason whenever it is waiting for something.

```mermaid
flowchart TB
    c(["created and vetted"]) --> p["pending"]
    p -->|"BGP established on every<br/>edge DPU with a slot"| r["ready"]
    r -->|"a session is no<br/>longer established"| p
    p -->|"delete"| d["deleting"]
    r -->|"delete"| d
    d -->|"its edge DPUs dropped it"| x(["row removed,<br/>slots freed"])
```

**Ready.** The DPUs that render an attachment are the configured edge DPUs that hold a slot for it, which are the edge DPUs of its VPC's group. Edge DPUs of other groups are not waited for. The attachment is `ready` when every one of them reports it `ready` for its current edge config version, which means the BGP session on that DPU's slot is established. One established session is not enough. An edge DPU reports an attachment as `pending` or `ready` and never as error, so a session that is down reads `pending` with the BGP state.

What the tenant reads:

- Just created: `pending`, `DPU edge-a has not reported it yet`.
- The customer has not configured its router: `pending`, `DPU edge-a: BGP active`.
- Both sessions up: `ready`, no message.
- `pending` for more than 5 minutes: still `pending`, `DPU edge-a: BGP active, for longer than expected`.
- An edge DPU whose last report is older than `edge_report_stale_after` (default 3 minutes): the state does not change. A `ready` attachment stays `ready` and reads `not confirmed since 2026-12-20T10:15:02Z: DPU edge-b stopped reporting`.

**Delete.** `DeleteInterconnectAttachment` marks the attachment and records each edge DPU that holds a slot for it, with that DPU's current edge config version. From that moment it reads `deleting`, it is left out of the edge config, and lookups by ID still return it with its slots. An edge DPU stops being waited for when it reports an applied version above the recorded one, because every such version was built without the attachment. When the last one has, the controller removes the row, and that frees the slots. Deleting an attachment twice changes nothing.

What the tenant reads:

- Deleted, `edge-b` has not applied the new config: `deleting`, `waiting for edge DPU edge-b to drop it`.
- `deleting` for more than 10 minutes: `deleting`, `waiting for edge DPU edge-b to drop it, for longer than expected`.
- Every edge DPU of the group dropped it: the attachment is no longer found.

The slots stay taken until then. A slot handed out earlier would let another attachment's peer reach the old VPC through an edge DPU that is behind. An edge DPU that left its group is still waited for, since it may still render the attachment.

**Fencing.** A DPU that will never report again, because it failed or was taken out of the site, is released by the operator with `nico-admin-cli dpu fenced <dpu machine id>`. The command records that the DPU is powered off or its uplinks are shut. Core then stops waiting for that DPU everywhere it waits for one, including the address holds of the public IP design. Core refuses the command for a DPU in `[[edge_dpus]]` and for one that reported within `edge_report_stale_after`. NICo programs no switch, so the fence rests on the operator's statement.

A VPC cannot be deleted while it has an attachment, including one that is still `deleting`. Deleting the VPC frees its VNI, and the VNI must not go to another VPC while an edge DPU still renders this one.

### 3.8 Redundancy and Failure

Every edge DPU of a group carries every attachment of the group's VPCs. With two edge DPUs in the group the customer gets two sessions and two paths, and prod's DPUs learn the office's prefixes from both. Both are in use at once: the standby prepend of section 3.1.1 applies to the routes of the internet slot and never to routes learned from an interconnect peer. The edge DPUs of other groups carry nothing of the VPC, and a failure in one group does not touch the VPCs of another.

| Failure | Effect |
|---|---|
| One session or one slot's link | That edge DPU loses the peer's routes and withdraws them from EVPN. The other edge DPU of the group keeps carrying traffic. The attachment reads `pending` and the message names the DPU and its BGP state. |
| One edge DPU stops reporting | The attachment keeps its state. After `edge_report_stale_after` the message says since when it is not confirmed and names the DPU. |
| The peer announces a prefix outside `remote_prefixes` | The edge DPU drops it. Sessions and state do not change. |
| No free interconnect slot on an edge DPU of the VPC's group | The create is refused and names the DPU. Nothing is stored. |
| Every edge group is at `edge_max_vpcs_per_dpu` | A create for a VPC that holds no edge slot is refused with `RESOURCE_EXHAUSTED`. VPCs already placed keep working and can take further edge services on their group. |
| An edge DPU is behind on a delete | The attachment stays `deleting` and keeps its slots on every edge DPU of the group. The message names the DPU. |
| An edge DPU joins a group | It carries every VPC of the group. Each attachment reads `pending` and names the new DPU until the customer configures that session. |
| An edge DPU leaves its group or the site during a delete | It is still waited for. The delete completes when it reports a config without the attachment, or when the operator records it fenced. |

### 3.9 API Surface

```protobuf
message InterconnectAttachmentConfig {
  common.VpcId vpc_id = 1;
  uint32 peer_asn = 3;
  repeated string remote_prefixes = 4;
}

message InterconnectAttachmentStatus {
  InterconnectAttachmentState state = 1;   // PENDING, READY, ERROR, DELETING
  repeated InterconnectSlot slots = 2;
  optional string message = 3;
}

message InterconnectSlot {
  string edge_dpu_machine_id = 1;
  uint32 vlan_id = 2;
  string local_address = 3;                // the edge DPU's side, in CIDR notation
  string peer_address = 4;                 // the peer router's address on the slot
}

message InterconnectAttachment {
  common.InterconnectAttachmentId id = 1;
  InterconnectAttachmentConfig config = 2;
  InterconnectAttachmentStatus status = 3;
  Metadata metadata = 4;
  string version = 5;
  google.protobuf.Timestamp created_at = 6;
  google.protobuf.Timestamp updated_at = 7;
}

message InterconnectAttachmentCreationRequest {
  optional common.InterconnectAttachmentId id = 1;
  common.VpcId vpc_id = 2;
  uint32 peer_asn = 4;
  Metadata metadata = 5;
  repeated string remote_prefixes = 6;
}
```

- RPCs: `CreateInterconnectAttachment`, `FindInterconnectAttachmentIds`, `FindInterconnectAttachmentsByIds` and `DeleteInterconnectAttachment`. There is no update RPC. Each has an `internal_rbac_rules.rs` entry for `ForgeAdminCLI` and `SiteAgent`. `MarkDpuFenced` has one for `ForgeAdminCLI` only.
- `FindInterconnectAttachmentIds` filters by `vpc_id` and `state`. A deleted attachment is listed until its row is removed, and it matches the `DELETING` state filter.
- `DeleteInterconnectAttachment` returns the attachment as it reads after the delete: `DELETING`, with its slots.
- admin-cli: `interconnect-attachment create`, `show` and `delete`, and `dpu fenced`.
- Site configuration: `interconnect_slots` and `group` under `[[edge_dpus]]` (section 3.1), `edge_max_vpcs_per_dpu` (section 3.1.1), `edge_report_stale_after`, and the optional `[edge_route_target]` with `asn` and `export` (section 3.3).
- Network config: `EdgeVpc` carries `edge_route_target` and `edge_route_target_export` (section 3.4).

### 3.10 Compatibility and Migration

The migrations add the `interconnect_attachments` table, the `edge_slot_assignments` table with the group of each assignment, the per-DPU edge config versions and the controller's queue tables. `[[edge_dpus]]` is optional configuration, and a site without it refuses attachments with `FAILED_PRECONDITION`. The `edge_vpcs` list of the network config is empty on every DPU that is not an edge DPU. Existing VPCs, peerings and routing profiles are not touched. `group` and `edge_max_vpcs_per_dpu` are optional: a site that sets no `group` has one group, `default`, and every edge DPU carries every VPC with an edge service, up to the cap.

`[edge_route_target]` is optional too. Without it a DPU that hosts instances renders the same configuration whether or not its VPC has an attachment, and an edge VPC imports and exports only the VPC's own target. With it, the DPUs of an FNN VPC that holds an edge slot render one more route-target import, and nothing else on them changes. `edge_route_target` is unset and `edge_route_target_export` is false in the network config of a site without the section. A site that already runs edge DPUs turns the section on in the two steps of section 3.3.

A site whose admin network is not on FNN turns `fnn.admin_vpc` on, and lets its agents apply it, before it lists edge DPUs.

A site that wired interconnects by hand can recreate them as attachments.

### 3.11 Implementation Milestones

Each step is one or more pull requests. Each pull request touches at most two of the review domains in `AGENTS.md` and leaves the tree working with no edge DPU configured.

1. This document.
2. Schema and model: the attachment table, its states, and the validation of peer ASN and remote prefixes.
3. Core: the create, find and delete RPCs, vetting against stored address space, RBAC and admin-cli.
4. Core: interconnect slots, their assignment, and slots in the status. Edge groups with `group` and `edge_max_vpcs_per_dpu`, group placement, joining and leaving a group, `EdgeVpc` and the edge config version come from milestone 4 of `vpc-public-ip.md` ([#10321](https://github.com/dsx-ai-factory/infra-controller/pull/10321)).
5. Core and agent: `EdgeInterconnect` in the edge config, and the slot interface, neighbor and filters in the FNN template.
6. Agent and Core: the BGP state report, the attachment on the shared edge lifecycle, and `dpu fenced`.
7. Core and agent: `[edge_route_target]`, its startup checks and the reserved `asn`, the two `EdgeVpc` fields, and the extra import on the VPC's other DPUs.

## 4. Technical Considerations

### 4.1 Security

- **Route targets are never caller input.** The request names a VPC, a peer ASN and prefixes. Core derives the VPC's own route target and its edge route target from site configuration and the VPC's VNI, and the edge DPU renders the VPC with those targets only. Nothing an attachment adds reaches a shared routing instance from the edge DPU.
- **A peered VPC learns the peer's routes.** With `[edge_route_target]` and `export = true`, the edge DPUs export under the edge route target, which only the VPC's own DPUs import. Core refuses to start with an `asn` that could make an edge route target equal a VPC's own target. Without the section a peered VPC does learn the remote prefixes, and the peer router has no route back to it.
- **A peer announces addresses it was not vetted for, or addresses inside the site.** Core refuses remote prefixes that are public, that overlap any VPC, segment or site prefix, or that another VPC's attachment already holds. The edge DPU filters to exactly the accepted list and drops a default route and the VPC's own space.
- **A peer learns more than the VPC.** The outbound route map permits only the VPC's prefixes.
- **A VPC imports another VPC's edge route target.** No routing profile, site import or VPC override can name a target under the edge `asn`.
- **A slot is reused too early.** A deleted attachment keeps its slots until every edge DPU that held one applied a config without it. Versions never repeat, so a late report of an older config releases nothing, and an edge DPU that left is waited for until it reports or is fenced.
- **An error reveals another tenant's address space.** An overlap error names the conflicting space only when it belongs to the attachment's own VPC.

### 4.2 Observability

Per attachment: the state, the message with the reason, and the slots with their VLAN and addresses. The message names the edge DPU the attachment waits for and that DPU's BGP session state, says when a wait runs longer than expected, and says since when a quiet DPU has not confirmed the attachment.

### 4.3 Scale

An edge DPU carries at most `edge_max_vpcs_per_dpu` routing instances for edge VPCs, one per VPC of its group, and one BGP neighbor per attachment of those VPCs. The site's edge VPC capacity is `edge_max_vpcs_per_dpu` times the number of groups. Attachments in a group are bounded by the interconnect slots on its edge DPUs, since each attachment takes one on every edge DPU of the group. The slots of an edge DPU need only cover the VPCs of one group. An attachment carries at most 64 remote prefixes. At a site without `[edge_route_target]` no DPU outside the edge DPUs changes its configuration. With it, each DPU of a VPC that holds an edge slot carries one more route-target import.

### 4.4 Acceptance Criteria

1. An operator lists interconnect slots under `[[edge_dpus]]`, and an attachment created for a VPC reports one slot per edge DPU of the VPC's group.
2. Once the customer configures both sessions, every edge DPU of the group reports BGP established and the attachment reaches `ready`.
3. Instances in the VPC reach the customer's prefixes and the customer reaches the instances, through either edge DPU of the group.
4. The customer learns only the VPC's prefixes.
5. A prefix outside `remote_prefixes`, a default route, or a prefix inside the VPC's own space from the customer is dropped.
6. A public remote prefix, one that overlaps address space in use at the site, and a peer ASN that is reserved or one of the site's own are refused at create.
7. Taking one session down keeps traffic flowing through the other edge DPU of the group, and the status names the DPU whose session is down.
8. A deleted attachment reads `deleting` and keeps its slots until every edge DPU of its group dropped it. Its slots are then assigned to a new attachment.
9. A VPC with an attachment cannot be deleted, and existing FNN tests pass unchanged.
10. At a site with `[edge_route_target]` and `export = true`, a VPC peered with the attachment's VPC learns the VPC's prefixes and none of the remote prefixes. Instances in the attachment's VPC still reach the customer's prefixes.
11. Core refuses to start with an `[edge_route_target]` whose `asn` is 0, 23456, above 65534 or the datacenter ASN, or that a routing profile's targets use. A VPC override with a target under that `asn` is refused.
12. At a site with two edge groups, VPCs that take their first edge service are placed on the groups alternately. Only the edge DPUs of a VPC's group render it, and the edge config version of the other group's DPUs does not change. When every group is at `edge_max_vpcs_per_dpu`, a create for a further VPC is refused with `RESOURCE_EXHAUSTED`.
13. An edge DPU added to a group carries every VPC of the group from its first edge config, and each attachment lists a slot on it. Core refuses to start when that DPU has too few free slots, or when an edge DPU that holds slots is configured under another group.
14. An attachment deleted while one of its edge DPUs is unreachable and removed from `[[edge_dpus]]` stays `deleting`, and its VPC cannot be deleted, until `dpu fenced` is run for that DPU. A report of an older edge config version that arrives late frees no slot.
15. In a VPC that also has a NAT gateway with an address, both edge DPUs of the group carry the attachment's traffic, whichever of them is preferred for the VPC's internet slot.
16. Core refuses to start with `[[edge_dpus]]` while `fnn.admin_vpc` is off. An edge DPU whose host runs no instance renders its edge VPCs in the FNN template next to the admin network.

## 5. Alternatives Considered

**Keep wiring interconnects by hand.** It works today, but NICo cannot vet prefixes, show state, or clean up.

**Terminate the session on the border pair, through a provider contract.** The border pair would hold a VRF per attachment, and NICo would state what it wants through a contract with the network team's automation. This needs a provider service at every site and a second source of readiness next to the DPU reports. The edge DPUs are devices NICo already renders, and they already carry the VPC for public IPs and NAT gateways. They host no tenant, so a customer session does not depend on a tenant host's DPU. The agent reads the BGP state itself, so readiness and the release of a slot follow what the device reports. A provider-backed port is later work (section 8).

**A VNI and route target per attachment.** The edge side would export each attachment's routes under a target of its own, and only the attachment's VPC would import it, so a peered VPC would not learn them. It needs a VNI pool, a new import on every DPU that carries the VPC for every attachment, and a release order for the VNI. The per-VPC edge route target keeps a peered VPC from learning the routes without any of that: its number half is the VPC's L3 VNI, so nothing is allocated or released, and the VPC's DPUs get one import however many attachments the VPC has. What a target per attachment would add is a way to import two attachments of one VPC separately. v1 has no use for that, because every DPU of the VPC needs the routes of all its attachments. The edge route target costs a site setting and a two-step rollout, and at a site that leaves it out a peered VPC keeps learning the remote prefixes.

**Use a routing profile per attachment.** Profiles already carry route-target imports. But profiles are site configuration that operators define, and a profile per attachment would mean a configuration change for every request.

**NICo configures the border routers directly.** NICo would carry vendor drivers and switch credentials for border devices it does not otherwise manage.

**Terminate on the DPU of a tenant host.** The session would depend on one host's DPU and its lifecycle. The edge DPUs are dedicated and every one in the VPC's group carries the attachment.

## 6. Relationship to Other Work

- **[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).** The tracking issue for VPC edge services. This document covers its interconnect item.
- **VPC public IPs and internet egress, VPC load balancing.** The other edge services from [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988), in sibling design documents. Public IPs placed on the edge and NAT gateways use the internet slots of the same edge DPUs, on the same group as the VPC's attachments. All of them share the edge groups, the slot assignment table, the edge config version, the DPU report and the lifecycle controller pattern.
- **[#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) (External VPC providers).** Independent of this design. A provider-backed interconnect port (section 8) would follow its contract rules.
- **VPC peering.** Unchanged. A peered VPC imports the attachment VPC's own route target. With `[edge_route_target]` and `export = true` it learns the VPC's prefixes and no remote prefix. Without the section it learns the remote prefixes too (section 3.3).
- **Tenant prefix overlap.** A VPC that shares address space with another VPC gets no edge slot, and a VPC with an edge slot cannot take a duplicate prefix. Remote prefixes are checked under the same lock as VPC prefixes.
- **Routing profiles.** Attachments do not change profiles. An edge VPC renders none of its profile's route targets. At a site with `[edge_route_target]`, Core appends the edge route target to the profile's imports it sends to the VPC's other DPUs while the VPC holds an edge slot.
- **[#982](https://github.com/dsx-ai-factory/infra-controller/issues/982) (modular SDN).** The edge DPU render is one way to realize an attachment. The object and its lifecycle do not depend on it.

## 7. Open Questions

1. **Edge route target by default.** `[edge_route_target]` is optional, and without it a VPC peered with the attachment's VPC learns the remote prefixes. Should a site with edge DPUs be required to set it, or should Core derive one when the section is absent?
2. **Customer default route.** Should an attachment be able to give the VPC a default route toward the customer, for sites that backhaul internet through the customer's network?
3. **IPv6.** Dual-stack attachments once FNN VPCs carry IPv6 prefixes.
4. **Ready with one session down.** An attachment is `ready` only while every edge DPU of its group has its session established. Should it stay `ready` while one session carries traffic, with the degraded DPU named in the message?
5. **The edge DPU's ASN.** The status reports each slot's VLAN and addresses. The peer router also needs the edge DPU's ASN for its neighbor statement. Should the slot carry it?
6. **Link addressing.** Slots come from site configuration. Should a tenant be able to choose the addresses to match the customer's plan?
7. **Duplicate tenant prefixes.** A VPC that reuses another VPC's prefix gets no attachment. Is it worth qualifying attachments for such VPCs?

## 8. Later Work

Designed in earlier revisions and not part of v1:

- `InterconnectPort`: an operator-managed customer port with vetted peer ASNs and prefixes, assigned to one tenant organization.
- An interconnect provider contract and manager that apply attachments to border routers.
- `maxPrefixes` on the session.
- `bfd` on the session.
- `sessionKey`, a write-only BGP session password.
- Per-leg status: BGP state, prefixes received and accepted.
- Generation fencing of provider calls.
- An update RPC for remote prefixes.
- `/v2` REST resources for attachments.

New with the edge route target:

- Core reports when every DPU of a VPC has the edge route target import, so the operator knows when `export = true` is safe to set.

New with edge groups:

- Moving a VPC from one edge group to another.
