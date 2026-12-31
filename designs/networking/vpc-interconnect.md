# VPC Interconnect

## Software Design Document

Statements about current behavior describe `main` at commit `348bb003924d4dca35755f9477054b05b220c8eb`.

Requirement: [#10318](https://github.com/dsx-ai-factory/infra-controller/issues/10318), split out of [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).

## Summary

NICo gives a tenant no way to connect an FNN VPC to its own network outside the site. Sites wire such a connection by hand on the border routers and in a routing profile, so each request waits on two manual changes, and NICo cannot vet the prefixes the customer announces, report whether the session is up, or clean up when the VPC is deleted. This design makes the connection a NICo object that Core vets and the GW DPUs (gateway DPUs) terminate.

- An `InterconnectAttachment` connects one VPC to a customer's router, such as an office or an on-premises datacenter, with eBGP. The session terminates on the GW DPUs (gateway DPUs) of the VPC's interconnect group, in the VPC's own routing instance.
- The operator provisions interconnect slots on each GW DPU in site configuration. A slot is a VLAN sub-interface on a DPU uplink with an address pair. Core assigns an attachment one free slot on every GW DPU of its VPC's group and reports the slots in the attachment's status, so the customer can configure the far end.
- GW DPUs with the same `group` back each other up. A group serves interconnects when its GW DPUs list interconnect slots, and a VPC's attachments all live on its one interconnect group. A GW DPU carries at most `gw_max_vpcs_per_dpu` VPCs, 20 by default. A site grows by adding a group.
- The request carries the VPC, the peer ASN and the prefixes the peer may announce. Core vets the prefixes like VPC address space: private, and overlapping nothing in use at the site. The GW DPU accepts only those prefixes from the peer and tells the peer only the VPC's prefixes.
- Routes learned from the peer enter EVPN under the VPC's GW route target, a second target per VPC that every site with GW DPUs sets through `[gw_route_target]`. The VPC's other DPUs import it next to the VPC's own target. A VPC peered with the attachment's VPC never imports it, so it does not learn the peer's routes.
- An attachment is `ready` when every GW DPU that holds a slot for it reports the BGP session established. A deleted attachment keeps its slots until every one of those DPUs dropped it.
- Everything is additive. A site with no GW DPU refuses attachments and sees no other change.

## 1. Introduction

An FNN VPC reaches other NICo VPCs at its site through peering, which imports the other VPC's own route target, `<datacenter_asn>:<vni>`. A routing profile under `fnn.routing_profiles` gives a VPC further route-target imports and exports, which is how it reaches shared services, and site prefixes record the address space VPCs draw from, with `DATACENTER_ONLY` as their only routing scope. A tenant has no way to ask NICo to connect a VPC to its own network. [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) lists this as one of the missing VPC services, and maintainers suggested starting with it because it stands on its own.

A site can already do this by hand. The network team builds a VRF on the border routers and peers it with the customer's router, and the operator gives the VPC a routing profile that imports the VRF's route target. Nothing in NICo knows the connection exists. NICo cannot check the prefixes the customer announces, cannot show the tenant whether the session is up, and cannot clean anything up when the VPC is deleted.

This design makes the connection a NICo object and terminates it on devices NICo already renders: the GW DPUs, which carry the other VPC services too. GW DPUs form groups, typically pairs, and a VPC's attachments live on one group, the VPC's interconnect group. Core knows which GW DPUs hold a slot for an attachment, sends them the session to render, reads the BGP state they report, and can tell when every one of them dropped a deleted attachment.

### 1.1 Purpose

Each part below takes over a step of the hand-built connection or adds what it lacks: slots replace the border VRF, vetting checks the customer's prefixes, and the lifecycle reports the session and cleans up.

1. Operator-provisioned interconnect slots on the GW DPUs: sub-interfaces toward interconnect routers, listed in site configuration.
2. An `InterconnectAttachment`: one eBGP peering between one VPC's routing instance and the customer's router, over one slot on each GW DPU of the VPC's group.
3. Vetting of the peer ASN and of the prefixes the peer may announce.
4. The GW DPU side: the slot interface, the BGP neighbor and its filters, rendered in the VPC's routing instance.
5. A lifecycle driven by what the GW DPUs report, shared with the other GW objects.

With no `[[gw_dpus]]` configured, attachments are refused and nothing else changes.

### 1.2 Definitions

- **GW DPU (gateway DPU).** The DPU of a server that runs no tenant instance, listed in `[[gw_dpus]]`. NICo configures it through DPF and HBN like any other DPU. It carries each VPC of its group in the VPC's own routing instance and runs the services that need a fixed address or a session with something outside the site: public IPs in GW placement, NAT gateways with an address, and interconnects.
- **GW group.** The GW DPUs that share a `group` name in `[[gw_dpus]]`, typically two. They back each other up. A group serves internet traffic when its GW DPUs list internet slots and interconnects when they list interconnect slots, and it may serve both (`vpc-public-ip.md` section 1.2). A VPC holds at most one group per function. In this document the VPC's group is its interconnect group: all its interconnect slots are on that group's GW DPUs.
- **Interconnect slot.** One sub-interface on a GW DPU uplink, with a VLAN, the DPU's address and the far end's address. The operator provisions it once, with a matching sub-interface on the far end. The far end is the eBGP peer.
- **Attachment.** One VPC peered with the customer's router. It holds one interconnect slot on every GW DPU of its VPC's group, and each slot carries its own BGP session.
- **GW VPC.** A VPC as a GW DPU carries it: a routing instance with the VPC's L3 VNI. It imports the VPC's own route target, `<datacenter_asn>:<vni>`, and the VPC's GW route target, and exports under the GW route target only (section 3.3).
- **GW route target.** `<gw_route_target.asn>:<vni>`, a second route target per VPC for the routes the GW DPUs export. Every site with GW DPUs sets `[gw_route_target]`.
- **Remote prefixes.** The prefixes the peer may announce, declared when the attachment is created.

### 1.3 Scope

In scope for v1:

- IPv4 eBGP between the customer's router and each GW DPU of the VPC's group, over an 802.1Q VLAN sub-interface.
- One attachment connects one VPC. A VPC can have several attachments, each with its own slots.
- Vetting of the peer ASN and the remote prefixes, and an inbound filter on the GW DPU that holds exactly the vetted prefixes.
- Status: a state, a message with the reason, and the assigned slots.

Out of scope for v1: IPv6 (open question 2), VPN tunnels over the internet, layer-2 extension, MACsec, a default route from the customer (open question 1), and the items in section 8.

#### 1.3.1 Assumptions, Constraints, Dependencies

- The site has at least one GW DPU in `[[gw_dpus]]`. A GW DPU that hosts an instance renders no GW VPCs.
- The site runs its admin network on FNN (`fnn.admin_vpc.enabled`). A GW DPU's host runs no instance, so the DPU renders the admin network, and its GW VPCs are added to that FNN rendering. Every DPU that carries an FNN VPC then renders one template. Core refuses to start with `[[gw_dpus]]` while admin FNN is off.
- The operator provisions every interconnect slot and its far end before an attachment can use it. Cross-connect orders and letters of authorization stay outside NICo.
- `[[gw_dpus]]` cannot be combined with `site_global_vpc_vni`. A GW DPU keeps its VPCs apart by VNI, and Core refuses to start with both set.
- A VPC that shares address space with another VPC cannot use the GW DPUs (section 3.6).

## 2. System Architecture

### 2.1 Where Each Service Lives

Two kinds of DPU do the work. A tray DPU is the DPU in front of a tenant host, and what it renders serves only its own host. A GW DPU, or gateway DPU, is the DPU of a server that runs no tenant instance, whose uplinks carry operator-provisioned VLAN slots to the border and to customer routers. It holds a copy of each VPC of its group, so to the VPC's tray DPUs it is one more VTEP of the VPC, and the services that need one fixed address or a session with something outside the site run there. GW DPUs come in groups, typically two, so one carries on when the other fails.

This document covers the interconnect slots of the GW DPUs. The internet slots belong to the sibling public IP and NAT gateway designs.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 240}}}%%
flowchart TB
    hosts["Tenant hosts<br/>bastion-1, db-1, web-1 to web-3"]
    dpu["Each host's own DPU<br/>VPC routing instance"]
    gw["GW DPUs of the VPC's GW groups<br/>one routing instance per VPC<br/>that uses them"]
    border["Border routers"]
    office["Customer router"]
    inet(("Internet"))
    hosts --> dpu
    dpu <-->|"EVPN"| gw
    gw -->|"internet slots"| border
    border --> inet
    gw <-->|"interconnect slots, eBGP"| office
    classDef focus stroke-width:3px
    class gw focus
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
        p1["Attachment is created"] --> p2["NICo Core vets it, assigns slots on the VPC's GW group"]
        p2 -->|"GW config"| p3["GW DPUs"]
        p3 -->|"BGP state per attachment"| p2
        p3 <-->|"EVPN, targets derived by Core"| p4["DPUs of VPC prod"]
    end
    t4 ~~~ p1
```

Today the connection exists only in the border's configuration and in a routing profile, and the two are kept in step by people. With this design one object holds the peer ASN and the prefixes the peer may announce. Core vets them, the GW DPUs render the session, and the attachment's status shows whether it is up.

### 2.3 The Running Example

The VPC service designs use one tenant, `acme`:

- VPC `prod`, prefix `10.20.0.0/16`, VNI 2024501. VPC `analytics`, `10.30.0.0/16`, VNI 2024502, is peered with it. The site's `datacenter_asn` is 64512. Instance `db-1` in `prod` has `10.20.1.20`.
- The site sets `[gw_route_target]` with `asn = 65000`, so prod's GW route target is `65000:2024501`.
- acme's office network is `172.16.0.0/16` behind AS 65010.
- The site has two GW DPUs, `gw-a` and `gw-b`, in one GW group, `a`. Machine IDs are shortened to these names in the examples. Each has an interconnect slot on VLAN 812 of uplink `p0_if`: `100.64.250.2/30` toward `100.64.250.1` on `gw-a`, and `100.64.250.6/30` toward `100.64.250.5` on `gw-b`.
- The attachment `acme-office` peers `prod` with the office router over those two slots.

End to end, `acme-office` works out as follows:

- **The request.** The tenant names `prod`, peer ASN 65010 and the remote prefix `172.16.0.0/16` (section 3.2).
- **What Core allocates.** This is prod's first interconnect slot, so Core places `prod` on group `a`, which serves interconnects, and assigns it slot VLAN 812 on both GW DPUs, with `100.64.250.2/30` on `gw-a` and `100.64.250.6/30` on `gw-b`. `prod` is the first VPC on them, so each gives its L3 VNI VLAN 1000, the lowest of `gw_l3vni_vlans`. Nothing else is allocated: the route targets `64512:2024501` and `65000:2024501` follow from the VNI, the peer ASN is the tenant's, and each GW DPU peers with the ASN it already uses in the fabric.
- **What each GW DPU renders.** One `GwVpc` for `prod` with `vni` 2024501, `vpc_prefixes` `10.20.0.0/16`, `gw_route_target` `65000:2024501` and `l3vni_vlan` 1000, holding one `GwInterconnect` with its own slot, `peer_asn` 65010 and `accepted_prefixes` `172.16.0.0/16` (sections 3.4 and 3.5).
- **Prefixes exchanged.** The office router announces `172.16.0.0/16` and learns `10.20.0.0/16` and longer prefixes inside it. prod's DPUs learn `172.16.0.0/16` under `65000:2024501`, and `analytics` does not (section 2.4).
- **One packet each way.** `db-1` reaches `172.16.4.10` in the office through `gw-a`, and the reply may come back through `gw-b` (section 3.5).

### 2.4 Routes

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    cust["acme's office router<br/>AS 65010, 172.16.0.0/16"]
    subgraph fabric["EVPN fabric"]
        vrf["GW DPUs, routing instance vpc_2024501<br/>import 64512:2024501 and 65000:2024501<br/>export 65000:2024501"]
        dpuA["DPUs of VPC prod<br/>VNI 2024501<br/>import 64512:2024501<br/>and 65000:2024501"]
        dpuB["DPUs of VPC analytics<br/>import 64512:2024501"]
    end
    cust -->|"announces 172.16.0.0/16"| vrf
    vrf -->|"advertises 10.20.0.0/16<br/>and longer prefixes inside it"| cust
    vrf -->|"172.16.0.0/16<br/>RT 65000:2024501"| dpuA
    dpuA -->|"prod's routes<br/>RT 64512:2024501"| vrf
    dpuA -->|"prod's routes<br/>RT 64512:2024501"| dpuB
```

- Each GW DPU carries `prod` as a routing instance with prod's L3 VNI. It imports prod's own target `64512:2024501` and prod's GW route target `65000:2024501`, and it exports under `65000:2024501`. Routing profile targets, the common internal target and the site's additional imports are left out of a GW VPC.
- The GW DPU accepts from the office router only prefixes inside `172.16.0.0/16`, tags them, and exports the tagged routes to EVPN under prod's GW route target. prod's DPUs import that target because `prod` holds a slot on the GW DPUs.
- Toward the office router, the GW DPU advertises prod's prefixes and longer prefixes inside them. It advertises nothing else.
- A VPC peered with `prod` imports prod's own target and never the GW route target. `analytics` learns `10.20.0.0/16` from prod's DPUs and does not learn `172.16.0.0/16`.

### 2.5 Component Breakdown

- **Model and API.** `InterconnectAttachment` in `api-model`, `api-db` and `forge.proto`, with RBAC entries and admin-cli commands, in the shape of the other VPC GW objects.
- **Slots.** `interconnect_slots` and `group` under each `[[gw_dpus]]` entry in site configuration, and the site setting `gw_max_vpcs_per_dpu`. The `gw_slot_assignments` table records which attachment holds which slot. Slot details stay in configuration. Each assignment also records the group it was taken in, and a VPC's group for each function is read from its assignments.
- **Vetting.** The peer ASN is checked against the site's own ASNs. Remote prefixes are checked against the site's address space under the `tenant_prefix_overlap` lock that VPC prefix writers take.
- **GW config.** Core sends each GW DPU its `GwVpc` rows in the managed host network config, with one `GwInterconnect` per attachment, and an `gw_config_version` that identifies them. Each `GwVpc` carries the VPC's GW route target.
- **Report.** The agent reports the GW config version it applied and one `GwObjectStatus` per attachment, taken from the BGP session state.
- **Lifecycle.** One controller pattern serves all six GW object kinds: public IP, NAT gateway, load balancer, interconnect attachment, endpoint service and endpoint. Each kind supplies its table and which DPUs render an object.

## 3. Detailed Design

### 3.1 GW DPUs and Interconnect Slots

The operator lists the GW DPUs and their slots in site configuration:

```toml
gw_max_vpcs_per_dpu = 20   # default
gw_max_nat_rules_per_dpu = 360   # default
gw_l3vni_vlans = { start = 1000, end = 1999 }

[[gw_dpus]]
dpu_machine_id = "<machine ID of gw-a>"
group = "a"
interconnect_slots = [
  { uplink = "p0_if", vlan_id = 812, address = "100.64.250.2/30", gateway = "100.64.250.1" },
]

[[gw_dpus]]
dpu_machine_id = "<machine ID of gw-b>"
group = "a"
interconnect_slots = [
  { uplink = "p0_if", vlan_id = 812, address = "100.64.250.6/30", gateway = "100.64.250.5" },
]
```

- `group` names the GW group the DPU belongs to. It is optional and defaults to `default`. A name is 1 to 32 letters, digits, `-` or `_`, and Core refuses to start with any other.
- `uplink` is the DPU uplink the sub-interface is built on.
- `vlan_id` is from 1 to 4094. A VLAN is used once per uplink on one GW DPU, across internet and interconnect slots.
- `address` is the GW DPU's side of the slot, in CIDR notation.
- `gateway` is the far end of the slot and the eBGP peer. It lies inside `address`'s subnet and differs from the DPU's address.

The same entry holds `internet_slots`, `internet_routes` and `border_asn` for the internet-facing services. An attachment uses none of them, except that its peer ASN cannot equal a `border_asn`.

An attachment uses the VPC's interconnect group, and a group serves interconnects when its GW DPUs list interconnect slots (`vpc-public-ip.md` section 1.2). Core refuses to start when the GW DPUs of one group list different slot kinds, and names the group. Groups that serve one function are recommended, because NAT rule churn, or a revision a GW DPU refuses, stalls changes for every VPC on that GW DPU, interconnect VPCs included.

An attachment takes one interconnect slot on every GW DPU of its VPC's group, so the number of slots on the GW DPU with the fewest bounds the number of attachments in that group.

**L3 VNI VLANs.** A routing instance's L3 VNI needs a VLAN on the DPU. Left unset, HBN picks it from its reserved range, 65 VLANs (4000 to 4064) by default, and it hashes every routing instance again on each revision, so adding one VPC can move another VPC's L3 VNI interface. A GW DPU carries more routing instances than that range holds, so Core fixes the VLAN. `gw_l3vni_vlans` is the range Core takes them from. Core refuses to start when `[[gw_dpus]]` lists a GW DPU and the range is absent, when it holds fewer VLANs than `gw_max_vpcs_per_dpu`, or when it overlaps the `vlan-id` pool, HBN's reserved range or a slot's VLAN on any GW DPU. When a VPC takes its first slot on a GW DPU, Core gives it the lowest VLAN of the range that no other VPC holds on that DPU and records it on the slot assignment. Later slots of the VPC on that DPU carry the same VLAN, and it is free again once the VPC's last assignment there is gone, so a VPC that is still being dropped keeps it. Each GW DPU allocates on its own, and the GW DPUs of a group may give one VPC different VLANs. `GwVpc` carries it as `l3vni_vlan`. Tray DPUs carry one or two routing instances and leave the choice to HBN.

#### 3.1.1 GW Groups

GW DPUs with the same `group` back each other up. A group is typically two GW DPUs. A VPC that uses GW DPUs holds at most one group per function: its interconnect slots are all on its interconnect group and its internet slot on its internet group, which may be the same group. Only the GW DPUs of those groups render it.

**Preferred and standby.** The GW DPUs of a group do not share the work the same way for every service. Interconnect routes need no connection state, so every GW DPU of the group carries an attachment's traffic at the same time. A NAT gateway with an address keeps connection state on one GW DPU, so for a VPC's internet slot one GW DPU of the group is preferred and the others are standby. Core orders the group's GW DPUs per VPC by a hash of the VPC id and the DPU id, and across many VPCs each GW DPU is preferred for about the same share. A standby still renders the VPC's gateways, with the same addresses and rules. It exports the internet slot's routes, and announces the gateway addresses to the border, with its own ASN prepended `gw_standby_prepend` times (1 to 10, default 5), so the VPC's other DPUs and the border use it only when the preferred one is gone. Section 3.11 of the load balancing and NAT gateway design (`vpc-load-balancer.md`) has the details.

**Placement.** Core chooses a VPC's group for a function when the VPC takes its first slot of that kind. When the VPC's group for the other function serves this one too and has room, Core keeps the VPC there. Otherwise it considers the groups that serve the function where every GW DPU carries fewer than `gw_max_vpcs_per_dpu` VPCs, has a free slot of the kind needed and, for internet slots, has room for the VPC's NAT rules under `gw_max_nat_rules_per_dpu`, and takes the one with the fewest VPCs. Among equals it takes the first by name. The VPC stays on that group until its last slot of that kind is released, and every later GW object of the VPC with that function takes its slots there. A VPC is never spread over two groups for one function. The VPC does not store its groups. Each slot assignment records the group it was taken in, and the VPC's group for a function is the one on its assignments of that kind.

**The cap.** `gw_max_vpcs_per_dpu` is a site setting from 1 to 1000, and Core refuses to start with a value outside that range. It bounds the routing instances one GW DPU carries. The default of 20 matches the number of routing instances the DPU software is validated for. A site whose DPU software is validated for more raises it. `gw_max_nat_rules_per_dpu` bounds the NAT rules one GW DPU carries for public IPs and NAT gateways, as section 3.1 of `vpc-public-ip.md` defines. An interconnect attachment adds no NAT rules, so a VPC with only attachments fits any group under it.

**Refusal.** When every group that serves the function has a GW DPU at the cap, a create that needs a VPC's first slot of that kind is refused with `RESOURCE_EXHAUSTED`, and the message says a GW group must be added. When a group has room for the VPC but one of its GW DPUs has no free slot of the kind needed, the create is refused with `FAILED_PRECONDITION` and the message `GW DPU <id> has no free interconnect slot`. A VPC that already lives on a group gets the same `FAILED_PRECONDITION` when that group runs out of slots.

**Growth.** The operator adds a group: two more GW DPUs with their slots. New VPCs go to it because it has the fewest. Existing VPCs do not move.

**Example.** A site has groups `a` and `b` of two GW DPUs each and `gw_max_vpcs_per_dpu = 20`. The first VPC that needs GW DPUs goes to `a`, the second to `b`, the third to `a`, and so on. The site carries 40 VPCs on GW DPUs. The create for the 41st is refused with `RESOURCE_EXHAUSTED` until the operator adds group `c`.

**One group.** A site that sets no `group` has one group, `default`. Every GW DPU then carries every VPC that uses GW DPUs, up to the cap.

**Joining.** When Core starts, a GW DPU takes a slot for every GW object of the VPCs already on its group, the same way a create takes one. A GW DPU added to group `a` therefore carries every VPC of `a` from its first GW config, and each attachment of those VPCs lists a slot on it. Core refuses to start when the DPU lacks the free slots, and names the DPU and the number missing. The attachment reads `pending`, `DPU gw-c: BGP active`, until the customer configures the session on the new slot. The new DPU also enters the order of every VPC of the group, and it is the preferred GW DPU for the VPCs where its hash comes first.

**Leaving.** A GW DPU leaves when it is removed from `[[gw_dpus]]` or its machine leaves the site. Core sends it no GW rows from then on, and it no longer counts for placement or for an attachment's readiness. It keeps its slot assignments until it reports an applied GW config without them, or until the operator records it as fenced (section 3.7). A deleted attachment with a slot on it stays `deleting` until then, and its VPC cannot be deleted, so no VNI is reused while the DPU may still render it.

**Changing group.** Core refuses to start when a GW DPU's configured `group` differs from the group on the slot assignments it holds, and names the DPU. The operator moves a GW DPU by removing it, waiting until it has left, and adding it back under the new group.

### 3.2 Attachments

An attachment is created with the VPC, the peer ASN and the remote prefixes:

```text
nico-admin-cli interconnect-attachment create \
  --tenant-org-id acme \
  --vpc 9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10 \
  --peer-asn 65010 \
  --remote-prefix 172.16.0.0/16 \
  --name acme-office
```

The command sends an `InterconnectAttachmentCreationRequest`:

```json
{
  "tenant_organization_id": "acme",
  "vpc_id": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
  "peer_asn": 65010,
  "remote_prefixes": ["172.16.0.0/16"],
  "metadata": { "name": "acme-office" }
}
```

Core vets the request (section 3.6). In one transaction it takes the `tenant_prefix_overlap` lock, checks the remote prefixes against stored address space, inserts the attachment as `pending`, and assigns it the lowest free interconnect slot on every GW DPU of the VPC's group. A VPC that holds no interconnect slot yet is placed on a group that serves interconnects first (section 3.1.1). If a GW DPU of the group has no free slot, or no group has room for the VPC, the create fails and leaves nothing behind. The response carries the slots:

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
      { "gw_dpu_machine_id": "gw-a", "vlan_id": 812,
        "local_address": "100.64.250.2/30", "peer_address": "100.64.250.1" },
      { "gw_dpu_machine_id": "gw-b", "vlan_id": 812,
        "local_address": "100.64.250.6/30", "peer_address": "100.64.250.5" }
    ]
  },
  "metadata": { "name": "acme-office" }
}
```

Each slot tells the customer what to configure on its router: the VLAN, `peer_address` as the router's own address, and the host address of `local_address` as its BGP neighbor. The customer configures two sessions, one per GW DPU of the group.

An attachment has no update. The VPC, the peer ASN and the remote prefixes are fixed, and changing one means a new attachment. A second attachment in the same VPC may repeat the first one's remote prefixes, for a redundant peer.

### 3.3 Routes and Route Targets

An attachment adds no VNI of its own, and the request carries no route target. Core derives every target from site configuration and the VPC's L3 VNI. The peer's routes travel under the VPC's GW route target:

```toml
[gw_route_target]
asn = 65000      # administrator half; the number half is the VPC's L3 VNI
```

Every VPC has a GW route target, `<gw_route_target.asn>:<vni>`. For `acme-office`:

- Each GW DPU renders `prod` as routing instance `vpc_2024501` with L3 VNI 2024501. It imports `64512:2024501` and `65000:2024501`, so the GW DPUs keep learning prod's own prefixes and each other's GW routes. It exports under `65000:2024501` only.
- Routes accepted from the office router get tag 65103. The GW DPU's export policy toward EVPN permits that tag, so the routes leave under `65000:2024501`.
- Every other DPU that carries `prod` imports `65000:2024501` next to the targets it already imports. Core appends the GW route target to the route-target imports it sends for the VPC's routing profile. It does so only for an FNN VPC that holds a slot on GW DPUs.
- A peered VPC never imports a GW route target. Peering imports the other VPC's own target only. `analytics` learns prod's own prefixes, which prod's DPUs export under `64512:2024501`, and nothing the GW DPUs add: no remote prefix and no route of an internet slot.

**Why the section is required.** VPC peering imports the other VPC's whole own target. If the GW DPUs exported under it, a peered VPC would learn everything they export: the routes an interconnect peer announces, to which the peer router has no route back, and the default route of the VPC's internet slot, which would send the peered VPC's outside traffic to GW DPUs that do not translate it. Core therefore refuses to start when `[[gw_dpus]]` lists a GW DPU and `[gw_route_target]` is absent.

**Placing a VPC.** The VPC's other DPUs gain the import in the same network config change that gives the VPC its first GW slot. A DPU that has not applied it yet has no route through the GW DPUs, which it did not have before either.

**Changing `asn`.** A new `asn` moves every GW VPC to a new target at once, and each DPU loses the GW DPUs' routes until it applies the new network config. A site picks it once.

**Startup check.** Core refuses to start when `asn` is 0, 23456, above 65534, or the datacenter ASN. A route target with a four-byte ASN has room for a 16-bit number only, and VPC VNIs are larger, so the GW ASN is a two-byte one. A GW route target can therefore never equal the own target of any VPC.

**Reserved for GW route targets.** No other target may use the GW `asn`. Core refuses to start when a routing profile or `fnn.additional_route_target_imports` names a target under it, in imports or exports, and when a stored VPC override does. A VPC override that names one is refused with `INVALID_ARGUMENT`. Without this, a VPC could import `65000:2024501` and learn what prod's peers announce, without peering with `prod`.

Remote prefixes are vetted like VPC address space (section 3.6): no two VPCs at the site may hold the same remote prefix, and none may overlap a VPC prefix or a site prefix.

### 3.4 On the GW DPUs

Core sends a GW DPU one `GwVpc` per VPC that holds a slot on it, which are VPCs of its group only. A change to a VPC changes neither the rows nor the `gw_config_version` of a GW DPU in a group the VPC does not use.

An attachment's `GwInterconnect` goes only to the GW DPUs of the VPC's interconnect group. When the VPC's internet group is another group, that group's GW DPUs carry a `GwVpc` for the VPC too, with the internet slot and an empty `interconnects` list. The attachment's part is the `interconnects` list:

```protobuf
message GwVpc {
  string vpc_id = 1;
  uint32 vni = 2;
  // Every IPv4 prefix of the VPC: what interconnect peers are told.
  repeated string vpc_prefixes = 3;
  // ...fields of the internet slot...
  // One slot each; the slot's gateway is the eBGP peer.
  repeated GwInterconnect interconnects = 8;
  // Imported next to the VPC's own target; the only export target.
  common.RouteTarget gw_route_target = 9;
  // The L3 VNI's VLAN on this DPU, from gw_l3vni_vlans (section 3.1).
  uint32 l3vni_vlan = 10;
}

message GwInterconnect {
  string id = 1;
  GwSlotConfig slot = 2;      // uplink, vlan_id, address, gateway
  uint32 peer_asn = 3;
  // The remote prefixes Core vetted. The DPU accepts only these,
  // and longer prefixes inside them, from the peer.
  repeated string accepted_prefixes = 4;
}
```

The managed host network config also carries `gw_config_version`. Core keeps a number and a digest of the rows for each GW DPU. Each time Core builds the DPU's config and the digest differs, it stores the new digest and raises the number, so a version is never sent twice, even when the rows return to an earlier state. A deleted attachment is left out of the rows from the moment of the delete. The delete and the build both lock the DPU's version, so a version built before the delete is always lower than one built after it.

The agent reports back in `DpuNetworkStatus`: `applied_gw_config_version`, and in `gw_objects` one `GwObjectStatus` per attachment it renders. It reads the BGP neighbors of the VPC's routing instance and reports:

- `GW_OBJECT_STATE_READY` with message `BGP established` when the session to the slot's gateway is established.
- `GW_OBJECT_STATE_PENDING` with the session state, such as `BGP active`, in every other state. The message is `no BGP session yet` when the neighbor is not present and `BGP state unknown` when the state could not be read.

Core ignores a report whose `applied_gw_config_version` is no longer the DPU's current GW config version.

### 3.5 What the GW DPU Renders

For `acme-office`, `gw-a` renders the following in NVUE. The fragment is abridged to the attachment's parts.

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
      GW_VPC_PREFIX_LIST_2024501:      # permit 10.20.0.0/16 up to /32, deny the rest
      GW_PEER_2024501_1_IN:            # permit 172.16.0.0/16 up to /32, deny the rest
    route-map:
      gw_to_peer_2024501:              # permit GW_VPC_PREFIX_LIST_2024501, deny the rest
      gw_from_peer_2024501_1:
        rule:
          '10': # deny a default route
          '20': # deny GW_VPC_PREFIX_LIST_2024501
          '30': # permit GW_PEER_2024501_1_IN, set tag 65103, remove communities
          '65535': # deny the rest
      dpu_to_evpn:
        rule:
          '6':  # permit tag 65103
vrf:
  vpc_2024501:
    evpn:
      vlan: 1000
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
                    route-map: gw_from_peer_2024501_1
                  outbound:
                    route-map: gw_to_peer_2024501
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

`gw-b` renders the same with `100.64.250.6/30` and neighbor `100.64.250.5`.

The inbound route map drops a default route and anything inside the VPC's own prefixes before it looks at the accepted list, and it removes communities and large communities from what it accepts. No NAT or ACL applies on an interconnect slot: traffic between the VPC and the peer is routed untranslated. The GW DPU peers with its own ASN, the one it uses in the fabric.

When a VPC prefix is added or removed, the `GwVpc` rows and their version change on the GW DPUs of the VPC's group, and those DPUs render the new prefix list.

A packet from `db-1` at `10.20.1.20` to `172.16.4.10` in the office, and the reply:

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant H as db-1<br/>10.20.1.20
    participant T as db-1's DPU
    participant A as gw-a
    participant B as gw-b
    participant R as Office router
    H->>T: to 172.16.4.10
    T->>A: VXLAN<br/>VNI 2024501
    A->>R: VLAN 812,<br/>to 100.64.250.1
    R->>B: reply on<br/>VLAN 812 to<br/>100.64.250.6
    B->>T: VXLAN<br/>VNI 2024501
    T->>H: reply
```

The DPU of `db-1` learned `172.16.0.0/16` from both GW DPUs under `65000:2024501` and sends the packet over VXLAN with prod's L3 VNI to one of them, here `gw-a`. `gw-a` routes it in `vpc_2024501` out of `p0_if.812` to its neighbor `100.64.250.1`, with both addresses unchanged. The office router learned prod's routes over both sessions and may send the reply to `gw-b`, which routes it over EVPN to db-1's DPU along the route that DPU exports under `64512:2024501`. Neither GW DPU keeps state for the flow, so each direction can use either one.

**No transit.** Traffic that arrives on an interconnect slot is forwarded only to the VPC's own prefixes. The agent binds an inbound ACL to each interconnect slot that permits destinations in the VPC's prefixes and the slot's own address and drops the rest. The VPC's routing instance on a GW DPU also holds the default route of the VPC's internet slot and the prefixes of its other attachments, and whatever the customer router sends toward the slot, the ACL keeps those out of its reach: an attachment never carries traffic to the internet or to another attachment.

### 3.6 Vetting

Core refuses an attachment when:

1. The site has no GW DPU. The error is `FAILED_PRECONDITION`.
2. The peer ASN is reserved: 0, 23456, 65535 or 4294967295.
3. The peer ASN is one of the site's own: the `border_asn` of a GW DPU, the datacenter ASN or the site ASN. Peering with one of those would turn the session internal or loop routes.
4. The remote prefix list is empty or has more than 64 entries. Exact duplicates in the request are dropped first.
5. A remote prefix is IPv6, is not in canonical CIDR form, or has a length outside /8 through /32.
6. A remote prefix lies outside `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16` and `100.64.0.0/10`. The interconnect carries only private remote space.
7. A remote prefix overlaps a configured deny prefix or site fabric prefix.
8. A remote prefix overlaps stored address space: a VPC prefix or network segment prefix of any VPC, a site prefix, or a remote prefix of an attachment in another VPC. Attachments that are being deleted still count.
9. The VPC does not exist, is not owned by `tenant_organization_id` (`INVALID_ARGUMENT`), or shares address space with another VPC. A GW DPU carries every VPC that holds a slot on it and takes routes from interconnect peers, so a VPC with a reused prefix gets no slot.
10. The VPC holds no interconnect slot yet and every group that serves interconnects is at `gw_max_vpcs_per_dpu`. The error is `RESOURCE_EXHAUSTED` and says a GW group must be added.
11. A GW DPU of the VPC's group has no free interconnect slot. The error is `FAILED_PRECONDITION` and names the DPU.

The overlap error names the conflicting space only when it belongs to the attachment's own VPC. Any other conflict reads `overlaps address space already in use at the site`, because that space may belong to another tenant.

The check in point 8 and the insert run in one transaction under the `tenant_prefix_overlap` lock, so a VPC prefix or attachment created at the same moment cannot slip between them. The reverse checks hold too:

- `CreateVpcPrefix` refuses a prefix that overlaps a remote prefix of any attachment.
- `CreateVpcPrefix` refuses a prefix that duplicates another VPC's address space while either VPC holds a GW slot.
- Core refuses to start when stored state has a VPC that holds a GW slot and shares address space with another VPC.

On the GW DPU, the inbound prefix list holds exactly the vetted remote prefixes and the outbound list holds only the VPC's prefixes. A remote prefix shorter than /8 is refused and the inbound route map denies a default route, so a peer cannot attract the VPC's default traffic.

### 3.7 Lifecycle

An attachment has four states: `pending`, `ready`, `error` and `deleting`. Its status always carries the state, and a message with the reason whenever it is waiting for something.

```mermaid
flowchart TB
    c(["created and vetted"]) --> p["pending"]
    p -->|"BGP established on every<br/>GW DPU with a slot"| r["ready"]
    r -->|"a session is no<br/>longer established"| p
    p -->|"delete"| d["deleting"]
    r -->|"delete"| d
    d -->|"its GW DPUs dropped it"| x(["row removed,<br/>slots freed"])
```

**Ready.** The DPUs that render an attachment are the configured GW DPUs that hold a slot for it, which are the GW DPUs of its VPC's group. GW DPUs of other groups are not waited for. The attachment is `ready` when every one of them reports it `ready` for its current GW config version, which means the BGP session on that DPU's slot is established. One established session is not enough. A GW DPU reports an attachment as `pending` or `ready` and never as error, so a session that is down reads `pending` with the BGP state.

What the tenant reads:

- Just created: `pending`, `DPU gw-a has not reported it yet`.
- The customer has not configured its router: `pending`, `DPU gw-a: BGP active`.
- Both sessions up: `ready`, no message.
- `pending` for more than 5 minutes: still `pending`, `DPU gw-a: BGP active, for longer than expected`.
- A GW DPU whose last report is older than `gw_report_stale_after` (default 3 minutes): the state does not change. A `ready` attachment stays `ready` and reads `not confirmed since 2026-12-20T10:15:02Z: DPU gw-b stopped reporting`.

**Delete.** `DeleteInterconnectAttachment` marks the attachment and records each GW DPU that holds a slot for it, with that DPU's current GW config version. From that moment it reads `deleting`, it is left out of the GW config, and lookups by ID still return it with its slots. A GW DPU stops being waited for when it reports an applied version above the recorded one, because every such version was built without the attachment. When the last one has, the controller removes the row, and that frees the slots. Deleting an attachment twice changes nothing.

What the tenant reads:

- Deleted, `gw-b` has not applied the new config: `deleting`, `waiting for GW DPU gw-b to drop it`.
- `deleting` for more than 10 minutes: `deleting`, `waiting for GW DPU gw-b to drop it, for longer than expected`.
- Every GW DPU of the group dropped it: the attachment is no longer found.

The slots stay taken until then. A slot handed out earlier would let another attachment's peer reach the old VPC through a GW DPU that is behind. A GW DPU that left its group is still waited for, since it may still render the attachment.

**Fencing.** A DPU that will never report again, because it failed or was taken out of the site, is released by the operator with `nico-admin-cli dpu fenced <dpu machine id>`. The command records that the DPU is powered off or its uplinks are shut. Core then stops waiting for that DPU everywhere it waits for one, including the address holds of the public IP design. Core refuses the command for a DPU in `[[gw_dpus]]` and for one that reported within `gw_report_stale_after`. NICo programs no switch, so the fence rests on the operator's statement.

A fence lasts until the DPU reports an applied GW config again. A fenced DPU that is powered on can bring back the configuration its agent last applied, and with it slots, VNIs and addresses that Core has given to other VPCs since. So a fenced DPU is reprovisioned before it returns, or its uplinks stay shut until it has reported a config from Core.

A VPC cannot be deleted while it has an attachment, including one that is still `deleting`. Deleting the VPC frees its VNI, and the VNI must not go to another VPC while a GW DPU still renders this one.

### 3.8 Redundancy and Failure

Every GW DPU of a group carries every attachment of the group's VPCs. With two GW DPUs in the group the customer gets two sessions and two paths, and prod's DPUs learn the office's prefixes from both. Both are in use at once: the standby prepend of section 3.1.1 applies to the routes of the internet slot and never to routes learned from an interconnect peer. The GW DPUs of other groups carry none of the VPC's attachments, and a failure in another group, including the VPC's internet group when that is a different one, leaves them alone.

| Failure | Effect |
|---|---|
| One session or one slot's link | That GW DPU loses the peer's routes and withdraws them from EVPN. The other GW DPU of the group keeps carrying traffic. The attachment reads `pending` and the message names the DPU and its BGP state. |
| One GW DPU stops reporting | The attachment keeps its state. After `gw_report_stale_after` the message says since when it is not confirmed and names the DPU. |
| The peer announces a prefix outside `remote_prefixes` | The GW DPU drops it. Sessions and state do not change. |
| No free interconnect slot on a GW DPU of the VPC's group | The create is refused and names the DPU. Nothing is stored. |
| Every group that serves interconnects is at `gw_max_vpcs_per_dpu` | A create for a VPC that holds no interconnect slot is refused with `RESOURCE_EXHAUSTED`. VPCs already placed keep working and can add more objects on their group. |
| A GW DPU is behind on a delete | The attachment stays `deleting` and keeps its slots on every GW DPU of the group. The message names the DPU. |
| A GW DPU joins a group | It carries every VPC of the group. Each attachment reads `pending` and names the new DPU until the customer configures that session. |
| A GW DPU leaves its group or the site during a delete | It is still waited for. The delete completes when it reports a config without the attachment, or when the operator records it fenced. |
| A GW DPU churns NAT rules or refuses a revision | Changes stall for every VPC on that GW DPU, interconnect VPCs included. On a group that serves only interconnects, no NAT rule of an internet VPC can stall an attachment, which is why single-function groups are recommended (section 3.1). |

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
  string gw_dpu_machine_id = 1;
  uint32 vlan_id = 2;
  string local_address = 3;                // the GW DPU's side, in CIDR notation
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
  string tenant_organization_id = 7;       // the caller's organization; must own the VPC
}
```

- RPCs: `CreateInterconnectAttachment`, `FindInterconnectAttachmentIds`, `FindInterconnectAttachmentsByIds` and `DeleteInterconnectAttachment`. There is no update RPC. Each has an `internal_rbac_rules.rs` entry for `ForgeAdminCLI` and `SiteAgent`. `MarkDpuFenced` comes with milestone 5 of `vpc-public-ip.md`.
- `FindInterconnectAttachmentIds` filters by `vpc_id` and `state`. A deleted attachment is listed until its row is removed, and it matches the `DELETING` state filter.
- `DeleteInterconnectAttachment` returns the attachment as it reads after the delete: `DELETING`, with its slots.
- admin-cli: `interconnect-attachment create`, `show` and `delete`. `dpu fenced` comes with milestone 5 of `vpc-public-ip.md`.
- Site configuration: `interconnect_slots` and `group` under `[[gw_dpus]]` (section 3.1), `gw_max_vpcs_per_dpu` and `gw_max_nat_rules_per_dpu` (section 3.1.1), `gw_report_stale_after`, and `[gw_route_target]` with `asn`, required with GW DPUs (section 3.3).
- Site configuration: `gw_l3vni_vlans`, required with GW DPUs (section 3.1).
- Network config: `GwVpc` carries `gw_route_target` and `l3vni_vlan` (section 3.4).

### 3.10 Compatibility and Migration

The migrations add the `interconnect_attachments` table, the `gw_slot_assignments` table with the group and L3 VNI VLAN of each assignment, the per-DPU GW config versions and the controller's queue tables. `[[gw_dpus]]` is optional configuration, and a site without it refuses attachments with `FAILED_PRECONDITION`. The `gw_vpcs` list of the network config is empty on every DPU that is not a GW DPU. Existing VPCs, peerings and routing profiles are not touched. `group` and `gw_max_vpcs_per_dpu` are optional: a site that sets no `group` has one group, `default`, and every GW DPU carries every VPC that uses GW DPUs, up to the cap.

`[gw_route_target]` and `gw_l3vni_vlans` come with `[[gw_dpus]]`, and a site without GW DPUs leaves them out. At a site with them, the DPUs of an FNN VPC that holds a GW slot render one more route-target import, and nothing else on them changes. A DPU that hosts instances renders the same configuration whether or not its VPC has an attachment.

A site whose admin network is not on FNN turns `fnn.admin_vpc` on, and lets its agents apply it, before it lists GW DPUs.

A site that wired interconnects by hand can recreate them as attachments.

### 3.11 Implementation Milestones

Each step is one or more pull requests. Each pull request touches at most two of the review domains in `AGENTS.md` and leaves the tree working with no GW DPU configured.

1. This document.
2. Schema and model: the attachment table, its states, and the validation of peer ASN and remote prefixes.
3. Core: the create, find and delete RPCs, vetting against stored address space, RBAC and admin-cli.
4. Core: interconnect slots, their assignment, and slots in the status. GW groups with `group`, `gw_max_vpcs_per_dpu` and `gw_max_nat_rules_per_dpu`, group placement, joining and leaving a group, `GwVpc`, the L3 VNI VLAN on each slot assignment and the GW config version come from milestone 4 of `vpc-public-ip.md`, and `[gw_route_target]` with its startup checks and the extra import on the VPC's other DPUs from the step that follows it ([#10321](https://github.com/dsx-ai-factory/infra-controller/pull/10321)).
5. Core and agent: `GwInterconnect` in the GW config, and the slot interface, neighbor and filters in the FNN template.
6. Agent and Core: the BGP state report and the attachment on the shared GW lifecycle. The lifecycle and `dpu fenced` come from milestone 5 of `vpc-public-ip.md`.
7. REST: tenant resources for attachments under `/v2`, with the same validation and status as the gRPC API, in the style of `vpc-peering`. `POST` and `GET /v2/org/{org}/nico/interconnect-attachment` create and list, with `siteId`, `vpcId` and `status` filters, and `GET` and `DELETE /v2/org/{org}/nico/interconnect-attachment/{id}` read and delete. There is no `PATCH`, since an attachment has no update, and the handlers reach Core through the site agent like the VPC peering handlers.

## 4. Technical Considerations

### 4.1 Security

- **A VPC of another tenant.** The request names the caller's organization, and Core refuses it unless that organization owns the VPC.
- **A customer router uses the VPC as a transit path.** The slot's inbound ACL permits only the VPC's prefixes and the slot's own address, so traffic from the customer cannot leave through the VPC's internet slot or reach another attachment (section 3.5).
- **Route targets are never caller input.** The request names a VPC, a peer ASN and prefixes. Core derives the VPC's own route target and its GW route target from site configuration and the VPC's VNI, and the GW DPU renders the VPC with those targets only. Nothing an attachment adds reaches a shared routing instance from the GW DPU.
- **A peered VPC learns the peer's routes.** The GW DPUs export under the GW route target, which only the VPC's own DPUs import. Core refuses to start with GW DPUs and no `[gw_route_target]`, and with an `asn` that could make a GW route target equal a VPC's own target.
- **A peer announces addresses it was not vetted for, or addresses inside the site.** Core refuses remote prefixes that are public, that overlap any VPC, segment or site prefix, or that another VPC's attachment already holds. The GW DPU filters to exactly the accepted list and drops a default route and the VPC's own space.
- **A peer learns more than the VPC.** The outbound route map permits only the VPC's prefixes.
- **A VPC imports another VPC's GW route target.** No routing profile, site import or VPC override can name a target under the GW `asn`.
- **A slot is reused too early.** A deleted attachment keeps its slots until every GW DPU that held one applied a config without it. Versions never repeat, so a late report of an older config releases nothing, and a GW DPU that left is waited for until it reports or is fenced. A fenced DPU returns only after reprovisioning or with its uplinks shut until it has reported (section 3.7).
- **An error reveals another tenant's address space.** An overlap error names the conflicting space only when it belongs to the attachment's own VPC.

### 4.2 Observability

Per attachment: the state, the message with the reason, and the slots with their VLAN and addresses. The message names the GW DPU the attachment waits for and that DPU's BGP session state, says when a wait runs longer than expected, and says since when a quiet DPU has not confirmed the attachment.

### 4.3 Scale

A GW DPU carries at most `gw_max_vpcs_per_dpu` routing instances for GW VPCs, one per VPC of its group, and one BGP neighbor per attachment of those VPCs. The site's GW VPC capacity is `gw_max_vpcs_per_dpu` times the number of groups. Attachments in a group are bounded by the interconnect slots on its GW DPUs, since each attachment takes one on every GW DPU of the group. The slots of a GW DPU need only cover the VPCs of one group. A VPC whose internet group is another group takes a routing instance on that group's GW DPUs as well. An attachment carries at most 64 remote prefixes. At a site without `[gw_route_target]` no DPU outside the GW DPUs changes its configuration. With it, each DPU of a VPC that holds a GW slot carries one more route-target import.

### 4.4 Acceptance Criteria

1. An operator lists interconnect slots under `[[gw_dpus]]`, and an attachment created for a VPC reports one slot per GW DPU of the VPC's group.
2. Once the customer configures both sessions, every GW DPU of the group reports BGP established and the attachment reaches `ready`.
3. Instances in the VPC reach the customer's prefixes and the customer reaches the instances, through either GW DPU of the group.
4. The customer learns only the VPC's prefixes.
5. A prefix outside `remote_prefixes`, a default route, or a prefix inside the VPC's own space from the customer is dropped.
6. A public remote prefix, one that overlaps address space in use at the site, a peer ASN that is reserved or one of the site's own, and a VPC that the named organization does not own are refused at create.
7. Taking one session down keeps traffic flowing through the other GW DPU of the group, and the status names the DPU whose session is down.
8. A deleted attachment reads `deleting` and keeps its slots until every GW DPU of its group dropped it. Its slots are then assigned to a new attachment.
9. A VPC with an attachment cannot be deleted, and existing FNN tests pass unchanged.
10. A VPC peered with the attachment's VPC learns the VPC's prefixes, none of the remote prefixes and no default route from the GW DPUs. Instances in the attachment's VPC still reach the customer's prefixes.
11. Core refuses to start with `[[gw_dpus]]` and no `[gw_route_target]`, and with a `[gw_route_target]` whose `asn` is 0, 23456, above 65534 or the datacenter ASN, or that a routing profile's targets use. A VPC override with a target under that `asn` is refused.
12. At a site with two GW groups, VPCs that first need GW DPUs are placed on the groups alternately. Only the GW DPUs of a VPC's group render it, and the GW config version of the other group's DPUs does not change. When every group is at `gw_max_vpcs_per_dpu`, a create for a further VPC is refused with `RESOURCE_EXHAUSTED`.
13. A GW DPU added to a group carries every VPC of the group from its first GW config, and each attachment lists a slot on it. Core refuses to start when that DPU has too few free slots, or when a GW DPU that holds slots is configured under another group.
14. An attachment deleted while one of its GW DPUs is unreachable and removed from `[[gw_dpus]]` stays `deleting`, and its VPC cannot be deleted, until `dpu fenced` is run for that DPU. A report of an older GW config version that arrives late frees no slot.
15. In a VPC that also has a NAT gateway with an address on the same group, both GW DPUs of the group carry the attachment's traffic, whichever of them is preferred for the VPC's internet slot.
16. Core refuses to start with `[[gw_dpus]]` while `fnn.admin_vpc` is off. A GW DPU whose host runs no instance renders its GW VPCs in the FNN template next to the admin network.
17. On a GW DPU, each VPC's routing instance has the L3 VNI VLAN Core assigned from `gw_l3vni_vlans`, and creating or deleting another VPC's attachment leaves it unchanged. Core refuses to start with a range that overlaps the `vlan-id` pool or a slot's VLAN, or holds fewer VLANs than `gw_max_vpcs_per_dpu`.
18. A VPC whose interconnect group differs from its internet group keeps both working: its instances reach the customer's prefixes through the interconnect group and the internet through the internet group. Core refuses to start when the GW DPUs of one group list different slot kinds.
19. Traffic from the customer router to a destination outside the VPC's prefixes, such as an internet address or a prefix of another attachment, is dropped on the GW DPU.

## 5. Alternatives Considered

**Keep wiring interconnects by hand.** It works today, but NICo cannot vet prefixes, show state, or clean up.

**Terminate the session on the border pair, through a provider contract.** The border pair would hold a VRF per attachment, and NICo would state what it wants through a contract with the network team's automation. This needs a provider service at every site and a second source of readiness next to the DPU reports. The GW DPUs are devices NICo already renders, and they already carry the VPC for public IPs and NAT gateways. They host no tenant, so a customer session does not depend on a tenant host's DPU. The agent reads the BGP state itself, so readiness and the release of a slot follow what the device reports. A provider-backed port is later work (section 8).

**A VNI and route target per attachment.** The GW side would export each attachment's routes under a target of its own, and only the attachment's VPC would import it, so a peered VPC would not learn them. It needs a VNI pool, a new import on every DPU that carries the VPC for every attachment, and a release order for the VNI. The per-VPC GW route target keeps a peered VPC from learning the routes without any of that: its number half is the VPC's L3 VNI, so nothing is allocated or released, and the VPC's DPUs get one import however many attachments the VPC has. What a target per attachment would add is a way to import two attachments of one VPC separately. v1 has no use for that, because every DPU of the VPC needs the routes of all its attachments. The GW route target costs one site setting.

**Use a routing profile per attachment.** Profiles already carry route-target imports. But profiles are site configuration that operators define, and a profile per attachment would mean a configuration change for every request.

**NICo configures the border routers directly.** NICo would carry vendor drivers and switch credentials for border devices it does not otherwise manage.

**Terminate on the DPU of a tenant host.** The session would depend on one host's DPU and its lifecycle. The GW DPUs are dedicated and every one in the VPC's group carries the attachment.

## 6. Relationship to Other Work

- **[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).** The tracking issue for VPC services. This document covers its interconnect item.
- **VPC public IPs and internet egress, VPC load balancing.** The other VPC services from [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988), in sibling design documents. Public IPs placed on the GW DPUs and NAT gateways use internet slots on the VPC's internet group, which may be the group of its attachments or another one. All of them share the GW groups, the slot assignment table, the GW config version, the DPU report and the lifecycle controller pattern.
- **[#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) (External VPC providers).** Independent of this design. A provider-backed interconnect port (section 8) would follow its contract rules.
- **VPC peering.** Unchanged. A peered VPC imports the attachment VPC's own route target. It learns the VPC's prefixes and no remote prefix (section 3.3).
- **Tenant prefix overlap.** A VPC that shares address space with another VPC gets no GW slot, and a VPC with a GW slot cannot take a duplicate prefix. Remote prefixes are checked under the same lock as VPC prefixes.
- **Routing profiles.** Attachments do not change profiles. A GW VPC renders none of its profile's route targets. Core appends the GW route target to the profile's imports it sends to the VPC's other DPUs while the VPC holds a GW slot.
- **[#982](https://github.com/dsx-ai-factory/infra-controller/issues/982) (modular SDN).** The GW DPU render is one way to realize an attachment. The object and its lifecycle do not depend on it.

## 7. Open Questions

1. **Customer default route.** Should an attachment be able to give the VPC a default route toward the customer, for sites that backhaul internet through the customer's network?
2. **IPv6.** Dual-stack attachments once FNN VPCs carry IPv6 prefixes.
3. **Ready with one session down.** An attachment is `ready` only while every GW DPU of its group has its session established. Should it stay `ready` while one session carries traffic, with the degraded DPU named in the message?
4. **The GW DPU's ASN.** The status reports each slot's VLAN and addresses. The peer router also needs the GW DPU's ASN for its neighbor statement. Should the slot carry it?
5. **Link addressing.** Slots come from site configuration. Should a tenant be able to choose the addresses to match the customer's plan?
6. **Duplicate tenant prefixes.** A VPC that reuses another VPC's prefix gets no attachment. Is it worth qualifying attachments for such VPCs?

## 8. Later Work

Not part of v1:

- `InterconnectPort`: an operator-managed customer port with vetted peer ASNs and prefixes, assigned to one tenant organization.
- An interconnect provider contract and manager that apply attachments to border routers.
- `maxPrefixes` on the session.
- `bfd` on the session.
- `sessionKey`, a write-only BGP session password.
- Per-leg status: BGP state, prefixes received and accepted.
- Generation fencing of provider calls.
- An update RPC for remote prefixes.
- Transit between the attachments of one VPC.

New with GW groups:

- Moving a VPC from one GW group to another.
