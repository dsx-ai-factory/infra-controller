# VPC Public IPs and Internet Egress

## Software Design Document

Revision history: 0.1 (2026-12-10), first draft. 0.2 (2026-12-11), the DPU observation carries its own version, routing overrides and force-delete are covered, FNN VPCs only, and fixes from review.

Statements about current behavior describe `main` at commit `348bb003924d4dca35755f9477054b05b220c8eb`.

Requirement: [#10319](https://github.com/dsx-ai-factory/infra-controller/issues/10319), split out of [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).

## Summary

- A public IP is a tenant object reserved from an operator pool. A **binding** attaches it to an instance, and the DPU in front of that instance's host does the translation. There is no NAT appliance, no central gateway and no state shared between hosts.
- One binding primitive covers everything internet-facing: **one-to-one** (a public IP for one private address), **listeners** (listed ports on a public IP, which several instances can share to form a load balancer), and **source translation** (outbound egress for a host's addresses).
- The DPU reaches the internet over a VLAN sub-interface of its uplinks toward an internet VRF on the leaf. The leaf side is configured once per port at commissioning, never per tenant. The link, the public /32s and the leaf's default never enter the VPC's routes in EVPN, so nothing a host does on the internet is visible to any other DPU.
- The DPU is the right place for these functions. Every packet of the host crosses it, outside the tenant's control and where security groups already apply, and each DPU holds only its own host's state, so capacity grows with the hosts and a failure touches one host. Only NICo configures HBN, the DPU's uplinks and what the DPU announces to the leaf, so only NICo can provide them. What consumers build on top, such as load-balancer services, DNS names and certificates, stays with them.
- Readiness and release reuse the existing DPU integration: per-DPU rendering through `GetManagedHostNetworkConfig`, observations through `RecordDpuNetworkStatus`, and `configs_synced`.

## 1. Introduction

An instance in an FNN VPC usually has a private address. NICo gives it no way to be reached on a public address and no way to reach the internet, unless the VPC's routing profile imports a default route from a gateway the site built by hand. The tenant connectivity guide says so directly: creating an FNN VPC "does not provision a public IP, NAT gateway, VPN endpoint, or SSH bastion".

An instance can be reachable today if its VPC prefix is itself public space and the network team routes it. That puts every instance address on the internet, ties the public address to the instance's lifetime, and spends public space on every instance address whether it needs one or not.

The discussion on [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) settled that a public IP is per address, in the sense of an AWS elastic IP: one public address mapped 1:1 to one private address on one interface. It also raised where NICo's part ends. The maintainers' position was that NICo provides primitives, such as anycast through host BGP, and consumers build products such as NAT gateways and load balancers on them.

This design answers that with the DPU. Translation for a bare-metal host belongs on the DPU in front of it. The DPU is the one point outside the tenant's control that all of the host's traffic crosses, and it carries only that host's state, so the function is spread across the site with no appliance in the path (section 2.2). Consumers can run their own workloads on a DPU as extension services, but only NICo configures HBN, the uplinks and what the DPU announces to the leaf, and translation for the host needs all three. On a DPU platform the translation itself is therefore the primitive, and NICo is the only component that can provide it. What a consumer builds on top, such as which instances back a service, how they scale, or their DNS names, stays with the consumer.

### 1.1 Purpose

1. Operator-defined public address pools.
2. A tenant `PublicIp` object: one address reserved from a pool in one VPC.
3. A `PublicIpBinding` object, the primitive: it attaches a public IP to an instance as one-to-one, listeners or source translation, and announces it always or only while a health check passes.
4. A per-VPC `internet_egress` setting with which Core manages source-translation bindings for every host in the VPC.
5. The DPU datapath: an internet link per host and VPC, translation rules on it, and the routing rules that keep it on the host.
6. Readiness from what the DPU reports, through the existing network-status path.

Everything is additive. A site with no public pools and no internet link VLANs sees no change.

### 1.2 Definitions

- **Public pool.** Public IPv4 addresses the operator gives NICo. One pool feeds tenant public IPs, another feeds the per-host egress addresses that Core manages.
- **Public IP.** One address from a public pool, reserved by a tenant in one VPC. It outlives the instances it is bound to.
- **Binding.** A public IP attached to one instance with one of three kinds of translation, and an announcement policy.
- **Internet link.** A VLAN sub-interface of a DPU uplink, in the VPC's VRF, with an eBGP session to the leaf's internet VRF. A DPU has one per uplink for each VPC with a binding on that DPU.
- **Internet VRF.** A VRF on each tray-facing leaf that holds the internet links of all its tray ports and reaches the internet through the site's border.

### 1.3 Scope

In scope for v1: IPv4, FNN VPCs on hosts with a DPU in DPU mode, the three binding kinds, per-host egress, and security groups applied to inbound traffic after translation.

Bindings need the DPU's HBN uplinks marked for translation. [#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796) marks them in NICo's DPF flavors, and check V1 covers a DPU that NICo provisions without DPF. Core refuses bindings on BF4 Astra, which runs Weave and XPlane instead of HBN, and on hosts without a DPU.

Out of scope for v1: IPv6 (open question 6), tenant-owned public blocks (open question 5), hosts without a DPU, and a shared NAT gateway that gives a whole VPC one egress address (the sibling load-balancer design covers it as an option).

#### 1.3.1 Assumptions, Constraints, Dependencies

- HBN translates only on uplink interfaces and their sub-interfaces, and only when the uplink is marked as an HBN uplink. [#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796) added that marking to NICo's DPF flavor.
- HBN evaluates one-to-one rules before port-translation rules.
- HBN's translation is not VRF-aware. Its connection tracking is one table for all of a DPU's VRFs, so a flow from one VRF can match an entry that a flow from another VRF created and leave with that VRF's public address. A DPU's VPCs with bindings therefore need prefixes that don't overlap (section 3.3).
- Each tray-facing leaf carries the same short list of VLAN sub-interfaces on every tray port, in the internet VRF, with eBGP toward the DPU. The network team configures this once per leaf. A leaf with 32 tray ports and four VLANs configures 128 neighbors with BFD, idle until a DPU has a link. A site whose leaves cannot carry that leaves `fnn.internet_links` unset and sees no change.
- The site's border gives the internet VRF a default route and announces the public pools to the internet.
- Core learns which leaf port each DPU uplink is cabled to from the LLDP neighbors the agent already reports.
- A VPC with internet links gets no default route from its routing profile. The leaf's default would otherwise take over destinations the profile's default reached. The operator lists the profiles that qualify (section 3.1).

## 2. System Architecture

### 2.1 Where Each Edge Service Lives

The same figure appears in all three edge-service designs for [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988). This document covers the parts on each host's own DPU.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    hosts["Tenant hosts<br/>bastion-1, db-1, web-1 to web-3"]
    dpu["Each host's own DPU<br/>public IPs, egress, load-balancer listeners<br/>(this document and the load-balancer design)"]
    edge["Edge pair, optional<br/>shared NAT gateway, with its own<br/>leaf link (load-balancer design)"]
    leaf["Leaf internet VRF<br/>same configuration on every tray port"]
    border["Border pair<br/>interconnect VRFs (interconnect design)"]
    inet(("Internet"))
    office["Customer router"]
    hosts --> dpu
    dpu -->|"VLAN sub-interfaces, eBGP"| leaf
    dpu <-->|"EVPN"| edge
    dpu <-->|"EVPN"| border
    leaf --> border
    border --> inet
    border <-->|"eBGP"| office
    classDef focus stroke-width:3px
    class dpu focus
```

### 2.2 Why the DPU

```mermaid
flowchart TB
    subgraph today["Today: a gateway the site builds"]
        t2["Host N"] --> tl["Leaf"]
        t1["Host 1"] --> tl
        tl -->|"EVPN default from<br/>the routing profile"| t3["Gateway VRF and NAT appliance<br/>state for every flow of every host"]
        t3 --> t4(("Internet"))
    end
    subgraph proposed["With this design: each host's own DPU"]
        p2["Host N"] --> d2["DPU N<br/>host N's state only"]
        p1["Host 1"] --> d1["DPU 1<br/>host 1's state only"]
        d2 -->|"VLAN sub-interface"| pl["Leaf internet VRF"]
        d1 -->|"VLAN sub-interface"| pl
        pl --> p4(("Internet"))
    end
    today ~~~ proposed
```

The same function, placed on a central appliance compared with placed on the host's DPU:

| | Central appliance | The host's DPU |
|---|---|---|
| Enforcement | Sees only what routing sends it. | Every packet of the host, outside the tenant's control, at the point where security groups already apply. |
| Capacity | Sized for the sum of every host's traffic and flows, and resized as the site grows. | One host's traffic and flows per DPU, so capacity grows with the hosts. |
| Failure | A failover moves or drops the state of every flow it carries. | A failure touches one host. Nothing is shared, so nothing fails over. |
| Path | Traffic detours through the appliance. | Host, leaf, border, with no detour. One-to-one and listener rules run in hardware, and port-translated flows do once connection tracking has set them up (V4). |
| Lifecycle | Learns about instances from outside NICo, so an address can keep pointing at a host after its instance is gone. | NICo removes a host's rules before the host goes to another tenant, with the release gate it already has. |
| Who can configure it | Whoever runs the appliance. | Only NICo configures HBN and the uplinks. |

The last row decides who provides it. Two other places can host the function, and neither keeps the right-hand column:

- **The tenant's host.** Host BGP can announce a public /32 today, and it scales and fails per host like the DPU. But the tenant controls it, the host holds the public address itself, and nothing ties an address to one tenant, because the allowed prefixes belong to the routing profile (section 5).
- **An extension service on the DPU.** A consumer can run a workload on the DPU and attach it to a VPC through a service-VPC slot. The slot is a /31 into the VPC's VRF, so the function reaches outside only through that VRF's routes, over EVPN to whatever gateway the profile brings. It can translate, but it cannot give the host its own path to the leaf or keep public routes out of EVPN. Those are HBN configuration on the uplinks, and NICo's API gives consumers no way to set them.

So for these functions the distributed function on the DPU is the primitive. NICo provides it, and products on top stay with consumers.

Today a VPC's internet traffic converges on whatever the site built, and NICo knows nothing about it. With this design each host translates its own traffic on its own DPU, and the public addresses are NICo objects that tenants see and control. A VPC uses one model or the other: a routing profile that brings a default from the site's gateway, or internet links (section 3.1).

### 2.3 The Running Example

All three designs use one tenant, `acme`:

- VPC `prod`, prefix `10.20.0.0/16`, VNI 2024501. VPC `analytics`, `10.30.0.0/16`, VNI 2024502, is peered with it.
- `bastion-1` has `10.20.1.5` on its physical interface and `10.20.2.5` on a virtual function. The tenant binds public IP `203.0.113.25` to `10.20.1.5`.
- `db-1` has `10.20.1.20` and no public IP. `prod` has `internetEgress: PerHost`, so db-1's DPU gets egress address `203.0.113.131`.
- `web-1`, `web-2` and `web-3` (`10.20.1.11` to `.13`) serve HTTPS behind `203.0.113.40` (the load-balancer design).
- An office network, `172.16.0.0/16` behind AS 65010, connects to `prod` (the interconnect design).
- Public pool `203.0.113.0/25`, egress pool `203.0.113.128/25`. bastion-1's DPU uplinks go to `leaf-12` and `leaf-13`, port `swp12` on each.

### 2.4 Layers

```mermaid
flowchart TB
    subgraph above["Built on bindings, by NICo or by a consumer"]
        a1["Attach a public IP<br/>to an instance"]
        a2["Per-host egress<br/>for a whole VPC"]
        a3["Load balancer<br/>NICo object or consumer controller"]
    end
    subgraph nico["Primitives only NICo can provide"]
        b["PublicIpBinding<br/>one-to-one, listeners, source translation<br/>announce always or while healthy"]
        l["Internet link<br/>per host, uplink and VPC"]
        p["Public pools<br/>and address reuse rules"]
    end
    subgraph dp["DPU datapath, rendered by the agent"]
        h["HBN: sub-interface, NAT rules, BGP to the leaf, EVPN exclusion"]
    end
    a1 --> b
    a2 --> b
    a3 --> b
    b --> l
    b --> p
    l --> h
```

### 2.5 Component Breakdown

Each part copies a pattern NICo already has:

- **Objects**: `PublicIp` and `PublicIpBinding` follow the network security group path: model in `api-model`, tables in `api-db`, RPCs in `forge.proto` with `internal_rbac_rules.rs` entries, admin-cli, and `/v2` REST.
- **Allocation**: public and egress addresses come from IPv4 resource pools, like `lo-ip`. Internet links take a VLAN from a fixed list and a /31 from the site's link plan, like service-VPC slots take a fixed slot and a /31 `link_prefix`.
- **Rendering**: Core adds the DPU's internet links to `ManagedHostNetworkConfigResponse`. The agent renders them through NVUE next to the VPC's VRF.
- **Observation**: the agent reports what HBN did in `DpuNetworkStatus`, as a complete replacement of its previous report, and names the network config version it describes, like `service_vpc_network_observation`.
- **Instance status**: an `internet` part with its own `configs_synced`, per the per-integration rule in `docs/architecture/networking_integrations.md`.

## 3. Detailed Design

### 3.1 Pools and Site Configuration

```toml
[pools.public-ipv4]
type = "ipv4"
prefix = "203.0.113.0/25"

[pools.public-ipv4-egress]
type = "ipv4"
prefix = "203.0.113.128/25"

[fnn.internet_links]
vlans = [3901, 3902, 3903, 3904]
link_plan = "/etc/nico/internet-link-plan.toml"
allowed_routing_profiles = ["INTERNAL"]
```

`vlans` is the list every tray port carries. A DPU takes the lowest free VLAN for each VPC that needs a link, so a host can have bindings in up to four VPCs with this list. A host with a physical interface and nine virtual functions in ten VPCs can bind public IPs in four of them. Most hosts carry their default route in one VPC and need one.

Core refuses to start if a link plan block overlaps a site prefix, a VPC prefix, `public-ipv4` or `public-ipv4-egress`, if `public-ipv4` and `public-ipv4-egress` overlap, if a public pool overlaps a VPC prefix, any routing profile's `allowed_anycast_prefixes` or the site's `anycast_site_prefixes`, or, where the interconnect design is configured, if the pools or the link plan overlap its link prefix. It refuses a VPC prefix that overlaps the link plan or a public pool, and a VPC routing override whose `allowed_anycast_prefixes` overlaps a public pool. The link sits in the tenant's VRF, so its addresses have to be ones no tenant can use. Pool entries are unique only within one pool, so two overlapping pools could hand the same address to two tenants.

`allowed_routing_profiles` names the profiles that bring the VPC no default route. A DPU's VRF has one routing table, so a host with a link sends every destination without a more specific route to the leaf, whatever its source. In a VPC whose profile brings a default, that would take over destinations the profile's default reached, such as datacenter networks, and send them to the internet. Limiting links to profiles without a default means the leaf's default diverts nothing that was reachable before. More specific routes the profile brings still win for their destinations. Core refuses a change to a profile outside the list while the VPC has bindings, and open question 7 asks whether a later version should support profiles that bring a default.

The check uses the profile as the VPC's routing overrides leave it. An override that sets `leak_default_route_from_underlay` or adds route-target imports can bring a default, so a VPC with one doesn't qualify, and Core refuses such an override while the VPC has bindings. Tenants can only pick profiles at or above their own access tier, and new tenants get `EXTERNAL` by default. A site that wants those tenants to have public IPs defines a profile at that tier with no default and lists it here.

### 3.2 Public IPs

```http
POST /v2/org/acme/nico/public-ip
{ "name": "bastion-1", "vpcId": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10" }
```

```json
{
  "id": "e0a4c2b9-1f7d-4a36-9b55-6d2e8c0f4a11",
  "name": "bastion-1",
  "vpcId": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
  "address": "203.0.113.25",
  "status": "Reserved"
}
```

A public IP belongs to one VPC and one organization, and Core refuses one in a VPC that isn't an FNN VPC. It is `Reserved` until it has a binding and `Bound` while it has one or more. Deleting it is refused while it is bound. An address returned to the pool is not handed out again until every DPU that rendered a binding of it has reported the binding gone (section 3.10).

### 3.3 Bindings

A binding attaches a public IP to one instance in the public IP's VPC.

```http
POST /v2/org/acme/nico/public-ip-binding
{
  "publicIpId": "e0a4c2b9-1f7d-4a36-9b55-6d2e8c0f4a11",
  "instanceId": "4f8a7d21-0c3e-4b9a-a6f1-2d7e5c9b0a33",
  "oneToOne": { "privateAddress": "10.20.1.5" }
}
```

It has one of three kinds:

- **`oneToOne`**: all traffic to the public IP goes to one private address of the instance, and traffic from that address leaves as the public IP. A public IP has at most one one-to-one binding, and a private address has at most one.
- **`listeners`**: listed protocols and ports on the public IP go to one private address, with a target port per listener, and replies leave from the public IP and listener port. A public IP can have listener bindings on several instances, all with the same listeners. The leaf spreads clients across them. This is the load-balancer case, and the sibling design covers it in detail.
- **`sourceTranslation`**: outbound only. Traffic from the instance's addresses in the VPC that sit behind one DPU and have no one-to-one binding leaves as the public IP, with ports translated. An instance has one per DPU that serves it in the VPC, which for most hosts is one. Two DPUs translating to one address would both announce it. Source translation covers TCP, UDP and ICMP. Other protocols from those addresses match no rule and leave with the private source, and the leaf's reverse-path filter drops them.

And one of two announcement policies:

- **`always`**: the DPU announces the public IP while the binding exists. The default for every kind.
- **`whileHealthy`**: the DPU checks the bound private address and announces the public IP only while the check passes. Listener bindings only.

Core refuses a binding when:

1. The instance is in another organization, has no interface in the public IP's VPC, or is on a host without a DPU in DPU mode.
2. The VPC's routing profile is not in `fnn.internet_links.allowed_routing_profiles`, or its routing overrides could bring a default (section 3.1).
3. The private address is not on the instance's interface in that VPC.
4. The public IP already has a binding of a different kind, or a second one-to-one or source-translation binding.
5. The private address already has a one-to-one binding and the new binding is a listener binding, or the reverse. HBN does not keep the order of one-to-one rules, so the two could match each other's replies (see the load-balancer design).
6. The DPU would need more internet links than the site's VLAN list allows.
7. The bound instance has no effective security group (open question 3).
8. The DPU already has bindings in another VPC whose prefixes overlap this VPC's. HBN's translation doesn't separate VRFs (section 1.3.1). Core also refuses a new VPC prefix that would create such an overlap while both VPCs have bindings on one DPU.

A binding is deleted with the instance it is bound to. Its public IP stays reserved to the tenant.

### 3.4 Internet Egress

```http
PATCH /v2/org/acme/nico/vpc/9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10
{ "internetEgress": "PerHost" }
```

With `PerHost`, Core keeps a source-translation binding for every instance in the VPC, one per DPU that serves it, with an address from `public-ipv4-egress`. Core creates it when the instance is allocated, refuses the allocation if the egress pool is empty, and deletes it when the instance is released or the VPC goes back to `None`. These bindings are marked as managed by the VPC and cannot be changed or deleted directly. Core refuses `PerHost` on a VPC that couldn't hold bindings (section 3.3). A tenant who wants a stable egress address for one host binds one of its own public IPs as `sourceTranslation` instead, and Core stops managing that instance's egress binding.

The egress binding is part of the host's network config from allocation, so the config version the DPU applies before the instance boots already includes it. Core adds no new wait to the machine state machine, and with a current agent the instance boots with egress in place. Core manages these bindings itself because they have to exist before the instance boots, and a consumer can create a binding only for an instance that already exists. A consumer that does not need that leaves the VPC at `None` and creates source-translation bindings itself.

One address per host is the price of keeping translation state on the host. About 4,000 hosts need a /20 of egress space, which is why `PerHost` is chosen per VPC. Sharing one address across hosts would need return traffic steered by port, which IP routing cannot do. A VPC that needs one stable address for all its hosts uses the optional shared NAT gateway in the load-balancer design.

### 3.5 The Internet Link

For each VPC with a binding on a DPU, the DPU gets one sub-interface per uplink, in the VPC's VRF, with a /31 and an eBGP session to that uplink's leaf.

The leaf side is configured once per port, so the /31 for a given leaf port and VLAN has to be fixed. The link plan assigns it, and Core finds each uplink's leaf port from the LLDP neighbors the agent reports:

```toml
# internet-link-plan.toml: one block per leaf, /31s in port order, VLANs in list order
[leaf.leaf-12]
block = "100.127.12.0/24"
ports = ["swp1", "swp2", "swp3", "swp4", "swp5", "swp6", "swp7", "swp8",
         "swp9", "swp10", "swp11", "swp12", "swp13", "swp14", "swp15", "swp16"]

[leaf.leaf-13]
block = "100.127.13.0/24"
ports = ["swp1", "swp2", "swp3", "swp4", "swp5", "swp6", "swp7", "swp8",
         "swp9", "swp10", "swp11", "swp12", "swp13", "swp14", "swp15", "swp16"]
```

With four VLANs, `swp12` (port index 11) and VLAN 3901 (index 0) get pair 44: `100.127.12.88/31` on leaf-12, with the leaf on `.88` and the DPU on `.89`, and `100.127.13.88/31` on leaf-13. The leaf automation renders the same plan, so neither side waits on the other. Open question 2 asks whether BGP unnumbered, which the DPU's underlay sessions already use, should replace the plan.

The leaf side, configured at commissioning, identical in shape on every tray port:

```text
interface swp12.3901
 vrf internet
 ip address 100.127.12.88/31
!
ip prefix-list FROM-TRAYS seq 10 permit 203.0.113.0/24 ge 32
ip prefix-list TO-TRAYS seq 10 permit 0.0.0.0/0
!
router bgp 65100 vrf internet
 neighbor TRAYS peer-group
 neighbor TRAYS remote-as external
 neighbor TRAYS ttl-security hops 1
 neighbor TRAYS password <bgp_leaf_session_password>
 neighbor TRAYS bfd
 neighbor 100.127.12.89 peer-group TRAYS
 address-family ipv4 unicast
  neighbor TRAYS prefix-list FROM-TRAYS in
  neighbor TRAYS prefix-list TO-TRAYS out
 exit-address-family
```

The leaf passes on the default it learns from the border and does not originate one, so a leaf that loses the border withdraws the default from every tray. Its tray sub-interfaces run strict reverse-path filtering (section 4.1).

On bastion-1's DPU, the agent renders the sub-interface and its rules through NVUE. The p1 side is the same with `p1_if.3901` and `100.127.13.89/31`:

```yaml
interface:
  p0_if.3901:
    type: sub
    base-interface: p0_if
    vlan: 3901
    ip:
      address:
        100.127.12.89/31: {}
      vrf: prod
    acl:
      pubip_in_2024501: { inbound: {} }
      pubip_out_2024501: { outbound: {} }
acl:
  pubip_in_2024501:
    type: ipv4
    rule:
      '10':
        match: { ip: { dest-ip: 203.0.113.25/32 } }
        action: { dest-nat: { translate-ip: { 10.20.1.5: {} } } }
  pubip_out_2024501:
    type: ipv4
    rule:
      '10':
        match: { ip: { source-ip: 10.20.1.5/32 } }
        action: { source-nat: { translate-ip: { 203.0.113.25: {} } } }
      '100':
        match: { ip: { source-ip: 10.20.2.5/32, protocol: tcp } }
        action: { source-nat: { translate-ip: { 203.0.113.130: {} }, translate-port: { 1024-65535: {} } } }
      '101':
        match: { ip: { source-ip: 10.20.2.5/32, protocol: udp } }
        action: { source-nat: { translate-ip: { 203.0.113.130: {} }, translate-port: { 1024-65535: {} } } }
      '102':
        match: { ip: { source-ip: 10.20.2.5/32, protocol: icmp } }
        action: { source-nat: { translate-ip: { 203.0.113.130: {} } } }
```

Rule 10 is bastion-1's one-to-one binding. Rules 100 to 102 are its egress binding, which covers `10.20.2.5` on the virtual function. Egress rules match only the host's own addresses without a one-to-one binding, so they never overlap a one-to-one rule and never translate another host's traffic.

In the VPC's BGP instance on the DPU:

- Each leaf session accepts only `0.0.0.0/0` and sets local preference 200 on it, so it also beats the default of the optional shared NAT gateway, which arrives over EVPN (load-balancer design). The profile brings no default (section 3.1), so the leaf's default is the host's only one. There is no static default. If both sessions drop, the default is withdrawn and the host has no internet path until one returns. BFD makes that take about a second.
- Addresses of the host without a translation on the link had no internet path before the binding and have none after. If they send to the internet anyway, the packets leave with a private source and the leaf's reverse-path filter drops them (check V6).
- The DPU announces the public addresses of its own bindings and nothing else, each with a BGP `network` statement backed by a blackhole static in the VRF. It never uses `redistribute static`: the VRF already holds the site's null routes as blackhole statics, and redistributing them would leak them to the leaf and into EVPN. A `whileHealthy` binding's statement exists only while its check passes.
- Both uplinks carry the same rules. Translation state lives in the DPU's connection tracking, which both uplinks share (validation check V3).

### 3.6 What Stays on the Host

```mermaid
flowchart TB
    leaf["Leaf internet VRF"]
    vrf["bastion-1's DPU<br/>VRF prod"]
    others["Other DPUs<br/>of VPC prod"]
    peer["DPUs of the peered<br/>VPC analytics"]
    leaf -->|"0/0, local<br/>preference 200"| vrf
    vrf -->|"203.0.113.25/32<br/>203.0.113.130/32"| leaf
    vrf -->|"instance routes,<br/>as today"| others
    vrf -->|"instance routes,<br/>as today"| peer
    vrf -.->|"never: link /31s, public<br/>/32s, leaf default"| others
    vrf -.->|"never"| peer
```

The VPC's export to EVPN excludes the link prefixes, the DPU's public /32s and every route learned from the leaf. The FNN VRF today redistributes connected routes and exports its table to EVPN, through the profile's `EXPORT_RT_<vrf>_V4` route map when the profile has per-prefix export targets. On a VRF with a link, the agent renders an export route map whose first entries deny those three sets and whose later entries are the profile's export entries, if any. A VRF without a link renders exactly as today. If they leaked, every other DPU in `prod`, and every DPU of a peered VPC, would learn the leaf default through bastion-1 and send its internet traffic over bastion-1's link, where it would leave with bastion-1's addresses or not be translated at all. Keeping the internet local to each host is what lets the design have no central part.

### 3.7 Packet Walks

Inbound to bastion-1:

1. A client at `198.51.100.7` sends to `203.0.113.25:22`. The border and leaf-12 route it to `100.127.12.89`, bastion-1's DPU.
2. On `p0_if.3901`, the inbound rule rewrites the destination to `10.20.1.5`.
3. The VRF routes it to bastion-1's physical interface, where its security group decides whether it passes.
4. The reply from `10.20.1.5` matches rule 10, leaves as `203.0.113.25` and follows the leaf default out.

Outbound from db-1, with no public IP:

1. `10.20.1.20` opens a connection to `198.51.100.7:443`.
2. The VRF's best default is the leaf's, so the packet goes out db-1's internet link.
3. The TCP egress rule rewrites the source to `203.0.113.131` and a free port, and HBN records the translation.
4. The reply arrives at the leaf for `203.0.113.131`, which only db-1's DPU announces, and HBN reverses the translation.

### 3.8 Network Config and Status

Core adds the DPU's internet links to its network config. Field numbers are the next free ones at the time of writing.

```protobuf
message ManagedHostNetworkConfigResponse {
  // ...existing fields...
  repeated InternetLinkConfig internet_links = 124;
}

message InternetLinkConfig {
  common.UUID internal_uuid = 1;      // stable per DPU, uplink and VPC
  common.VpcId vpc_id = 2;
  uint32 vpc_vni = 3;
  string uplink = 4;                  // "p0_if" or "p1_if"
  uint32 vlan_id = 5;                 // from fnn.internet_links.vlans
  string link_prefix = 6;             // IPv4 /31 from the link plan, DPU on the odd address
  repeated InternetBindingConfig bindings = 7;
}

message InternetBindingConfig {
  common.UUID binding_id = 1;
  string public_address = 2;
  oneof kind {
    OneToOneRule one_to_one = 3;
    ListenerRules listeners = 4;
    SourceTranslationRule source_translation = 5;
  }
  optional HealthCheck health_check = 6;  // present only for whileHealthy
}
```

Internet links are part of the host's network config, so a binding change advances the host's network config version, as a peering change does. The agent reports what HBN did as a complete replacement of its previous report, and names the network config version it describes, as `service_vpc_network_observation` does. The report's outer `network_config_version` isn't enough, because the agent keeps its last applied report when it skips an apply, so the two can describe different configs:

```protobuf
message DpuNetworkStatus {
  // ...existing fields...
  optional InternetNetworkStatusObservation internet_observation = 21;
}

message InternetNetworkStatusObservation {
  repeated InternetLinkObservation links = 1;
  optional string network_config_version = 2;   // the config this describes
}

message InternetLinkObservation {
  common.UUID internal_uuid = 1;
  string bgp_state = 2;               // the leaf session, as FRR reports it
  repeated InternetBindingObservation bindings = 3;
}

message InternetBindingObservation {
  common.UUID binding_id = 1;
  bool rules_installed = 2;           // HBN accepted the rules and installed them
  bool announced = 3;
  optional bool healthy = 4;          // whileHealthy only
  string message = 5;
}
```

Older agents leave `internet_observation` unset, so bindings on their hosts stay `Pending`. During a rolling Core upgrade, an older Core replica that records a DPU's status drops the observation it does not know, and that DPU's bindings show `Pending` until its next report.

### 3.9 Readiness

A binding is `Ready` when the DPU that renders it reports an internet observation for the host's current network config version with the binding's rules installed. Leaf sessions are shown on the binding's links and do not gate `Ready`: a leaf or border outage is not a configuration problem, and it already withdraws the routes. For a `whileHealthy` binding, readiness and health are separate too: a binding whose check fails is `Ready` with `healthy: false` and is not announced.

```mermaid
stateDiagram-v2
    [*] --> Pending: created, rendered into the DPU's network config
    Pending --> Ready: DPU reports rules installed for the current version
    Pending --> Error: DPU reports HBN refused the rules
    Ready --> Pending: a newer config not yet applied
    Error --> Pending: binding or config changed
    Ready --> Deleting: deleted, or instance released
    Pending --> Deleting
    Error --> Deleting
    Deleting --> [*]: DPU reports the rules gone
```

The instance status gains an `internet` part: its bindings with their state, its egress address, its links with their sessions, and `configs_synced`, which is true when every binding of the instance is `Ready`. It joins the aggregate `configs_synced` like the other integrations, for DPUs whose agent sends `internet_observation`. On a DPU with an older agent the bindings stay `Pending`, which the tenant sees on the bindings, and the instance is not held in `Configuring` by them.

```http
GET /v2/org/acme/nico/instance/4f8a7d21-0c3e-4b9a-a6f1-2d7e5c9b0a33
```

```json
"internet": {
  "configsSynced": true,
  "bindings": [
    { "publicIp": "203.0.113.25", "kind": "oneToOne", "privateAddress": "10.20.1.5", "status": "Ready" },
    { "publicIp": "203.0.113.130", "kind": "sourceTranslation", "managedByVpc": true, "status": "Ready" }
  ],
  "links": [
    { "uplink": "p0_if", "vlan": 3901, "bgpState": "Established" },
    { "uplink": "p1_if", "vlan": 3901, "bgpState": "Established" }
  ]
}
```

### 3.10 Release, Reassignment and Address Reuse

On termination, Core already waits for the DPU to report the isolated network config before the host can go to another tenant. That config has no internet links, so the host's links, rules and announcements are gone before the next tenant gets it, with no new gate.

Addresses follow one invariant: **a public address is never rendered on a DPU while another DPU still reports a binding of it**, except for listener bindings, which are shared on purpose. Two DPUs announcing the same one-to-one address would make the leaf spread its traffic across two hosts. So when a tenant moves a public IP from one instance to another, Core renders the new binding only after the old DPU reports the old one gone. An address that goes back to a pool is not allocated again until that report too. A DPU whose agent sends no `internet_observation` counts as clear once it reports the release's network config version, because an agent that does not send it never rendered a binding. A DPU that never reports, because it is powered off, holds the address. HBN starts from its saved configuration, so such a DPU would announce the address again when it boots, before the agent applies the new config. A provider admin can force-release the address only once the saved binding can't come back: the host was replaced or its DPU reimaged. Shutting its leaf ports isn't enough, because the saved bindings announce again when the ports reopen. Force-deleting a host is the same case. It skips release, so Core removes the host's bindings with the instance and holds every address it rendered on any of the host's DPUs, bindings still `Pending` included, until the host is ingested again and reports them gone, or a provider admin force-releases them after its DPU is reimaged. Holding only what the DPU last reported would miss a binding HBN applied before its report reached Core.

### 3.11 Failure Behavior

| Event | Effect |
|---|---|
| One uplink's leaf session drops | That leaf withdraws the host's /32s, and the DPU loses that path to the default. Traffic continues on the other uplink. BFD makes this take about a second. |
| Both leaf sessions drop | The default is withdrawn and the host has no internet path. Its public IPs are unreachable until a session returns. Bindings stay `Ready` and show both sessions down. |
| Leaf loses the border | The leaf withdraws the default from every tray port, and those hosts have no internet path until it returns. |
| HBN restarted or replaced | All of the host's traffic stops until the agent configures HBN again, as for any DPU config today. Port translations in flight reset. |
| Host or DPU powered off | Its sessions drop and its addresses are withdrawn. Nothing moves to another host, and the addresses stay with the host's bindings. |
| Agent stops | HBN keeps running the last configuration. Reports go stale and Core shows the bindings as stale. |
| Core unavailable | No change to any datapath. New bindings wait. |
| HBN refuses a rule set | That DPU's bindings go to `Error` with HBN's message. Other hosts are unaffected. |
| Public or egress pool empty | Creating a public IP, or allocating an instance in a `PerHost` VPC, is refused with `RESOURCE_EXHAUSTED`. |

### 3.12 Routable Site Prefixes

[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) also asked for a routable site-prefix scope, drafted in [#9307](https://github.com/dsx-ai-factory/infra-controller/pull/9307) and parked until the scope question is settled. This design does not need it. Public addresses come from operator pools that are never VPC prefixes, and a VPC prefix that should itself be routable remains a routing-profile matter. [#9307](https://github.com/dsx-ai-factory/infra-controller/pull/9307) can follow whatever is decided about `SitePrefixRoutingScope`.

### 3.13 API Surface

```protobuf
message PublicIp {
  common.UUID id = 1;
  string tenant_organization_id = 2;
  common.VpcId vpc_id = 3;
  string address = 4;
  Metadata metadata = 5;
  string version = 6;
  PublicIpStatus status = 7;          // RESERVED or BOUND
}

message PublicIpBinding {
  common.UUID id = 1;
  common.UUID public_ip_id = 2;
  common.InstanceId instance_id = 3;
  oneof kind {
    OneToOneRule one_to_one = 4;              // private_address
    ListenerRules listeners = 5;              // private_address, repeated (protocol, port, target_port)
    SourceTranslationRule source_translation = 6;  // names the DPU whose addresses it covers
  }
  optional HealthCheck health_check = 7;      // whileHealthy; listeners only
  bool managed_by_vpc = 8;
  string version = 9;
  PublicIpBindingStatus status = 10;          // state, DPU, healthy, announced, message
}
```

- RPCs: `CreatePublicIp`, `FindPublicIpIds`, `FindPublicIpsByIds`, `UpdatePublicIp` (metadata only), `DeletePublicIp`, and the same five for `PublicIpBinding`. Each gets an `internal_rbac_rules.rs` entry for `ForgeAdminCLI` and `SiteAgent`, like the network security group RPCs.
- VPC: `internet_egress` on the VPC create and update requests: `NONE` by default, or `PER_HOST`. The load-balancer design adds `GATEWAY`. REST spells them `None`, `PerHost` and `Gateway`.
- `ListenerRules` and `HealthCheck` are reserved here and defined in the load-balancer design, which implements them.
- REST: `/v2/org/{org}/nico/public-ip` and `/v2/org/{org}/nico/public-ip-binding`. Tenant admins manage their own organization's objects. Provider admins can read all of them and force-release an address held by a DPU that never reports, after that DPU is reimaged.
- admin-cli: `public-ip create|show|delete` and `public-ip bind|unbind`.

### 3.14 Validation on Hardware

Each check belongs to the milestone that introduces the behavior and must pass on a DPU before that milestone merges:

- **V1.** HBN translates on a VLAN sub-interface of the uplink in a tenant VRF, both directions, with one-to-one rules offloaded to hardware. Runs on a DPF-managed DPU and on one NICo provisions without DPF.
- **V2.** One-to-one rules match before port-translation rules on the same link.
- **V3.** Port translation survives replies that arrive on the other uplink.
- **V4.** Connection tracking: whether one-to-one flows use entries once port translation puts HBN in dynamic mode, and the forwarding rate of flows beyond the hardware table, which HBN handles in software.
- **V5.** Losing a leaf session withdraws the /32s and the default on that uplink within the BFD time, and traffic moves to the other uplink. With both sessions down the host has no default.
- **V6.** Strict reverse-path filtering on the leaf's tray sub-interfaces drops a spoofed source and accepts replies from any of several ECMP paths.
- **V7.** No other DPU, in the VPC or in a peered VPC, learns a link prefix, a public /32 or the leaf default. No null route reaches the leaf or EVPN. A VRF without a link renders byte for byte as before.
- **V8.** A public IP moved between instances is never announced by two DPUs at once.
- **V9.** Bindings in two VPCs on one DPU, with prefixes that don't overlap, translate independently on their own links.

### 3.15 Compatibility and Migration

Migrations add the `public_ips`, `public_ip_bindings` and internet link tables and the VPC's `internet_egress` column, defaulting to `NONE`. The network config and status fields are optional and ignored by older agents, whose bindings stay `Pending`, which is what the tenant should see. The pools and `fnn.internet_links` are optional configuration. [#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796), already merged, is the only prerequisite in the DPU flavor.

### 3.16 Implementation Milestones

Each step is its own pull request, touches at most two of the review domains in `AGENTS.md`, and leaves the tree working on a site with no public pools. Before milestone 2, V1 and V2 run on a DPU with hand-written NVUE. If either fails, the design stops there.

1. This document.
2. Schema: public IP, binding and internet link tables, and the VPC's `internet_egress` column.
3. Core: `PublicIp`, pool allocation, RPCs, RBAC and admin-cli.
4. Core: site configuration, link allocation per DPU from LLDP and the link plan, the one-to-one binding, and the network config fields.
5. Agent: the link, its rules, sessions, announcements and EVPN exclusion, and the observation, with golden files under `crates/agent/templates/tests` like the existing FNN renderings. Checks V1, V2, V5, V6, V7, V9.
6. Core: readiness, release gating and the instance's `internet` status. Check V8.
7. Core and agent: source translation and `internet_egress`. Checks V3, V4.
8. Listener bindings and `whileHealthy`: milestones 2 to 4 of the load-balancer design.
9. REST for all of the above.

## 4. Technical Considerations

### 4.1 Security

The host is untrusted. Everything below is enforced on the DPU or the leaf, which the tenant cannot configure.

- **A host spoofs another tenant's public IP as its source.** FNN does not filter host source addresses today, and a spoofed source matches no translation rule, so the packet would leave untranslated. The leaf's tray sub-interfaces run strict reverse-path filtering: the /32 of another tenant's address is reachable through another port, so the packet is dropped (V6).
- **A host announces public addresses or a default through host BGP.** Host-announced prefixes are filtered by the routing profile, and Core refuses a public pool that overlaps any profile's allowed set, the site's anycast prefixes or a VPC override's allowed set (section 3.1). Nothing learned from the host is ever sent to the leaf: the link announces only Core-assigned /32s.
- **A host attacks the link's BGP session.** The link's addresses are in the tenant VRF and reachable from the host. The DPU drops host traffic to the link prefixes, the sessions use `ttl-security hops 1` and the site's `bgp_leaf_session_password`, and the leaf accepts BGP on each sub-interface only from the DPU's plan address.
- **A tenant binds an address or an instance it does not own.** Core checks the organization of both, and REST scopes every call to the caller's organization.
- **A new public IP opens a host to the internet.** Inbound traffic passes the instance's security group after translation, on the same DPU, and Core refuses a binding to an instance with no effective security group.
- **An address is announced from two hosts.** The reuse invariant in section 3.10. Force-release requires reimaging the old host's DPU first, because it would announce the address again on boot or when its ports reopen.
- **Internet traffic leaks into private destinations, or the reverse.** Links are allowed only in VPCs whose routing profile brings no default, so the leaf's default takes over no destination the profile reached (section 3.1).

### 4.2 Observability

Per binding: state, the rendering DPU, HBN's outcome, announcement and health. Per DPU: internet links with BGP state, rules installed, translated sessions in use. Per pool: free, reserved and bound addresses. Metrics: bindings not ready, by reason; time from create to `Ready`; time from health failure to withdrawal.

### 4.3 Scale

- Internet links per host: one per uplink for each VLAN in the list, four VPCs in the example.
- Rules per DPU: a few per binding. A DPU carries only its own host's rules, so nothing grows with the size of the site.
- Translated flows: the connection-tracking size in the DPU flavor bounds the flows a host has in hardware. Flows beyond it are forwarded in software on the DPU.
- The leaf holds one /32 per bound address on its ports. Nothing is central.

### 4.4 Acceptance Criteria

1. A tenant reserves a public IP, binds it one-to-one, and reaches the instance from outside once the binding is `Ready`. Outbound traffic from that address leaves as the public IP.
2. With `PerHost` egress, an instance address without a public IP reaches the internet as its host's egress address. With `None`, it gets no internet access through the link.
3. No other DPU, in the VPC or a peered VPC, learns a link prefix, a public /32 or the leaf default.
4. Inbound traffic not allowed by the security group is dropped after translation.
5. A spoofed source from a host is dropped at the leaf.
6. Moving a public IP between instances never has two DPUs announcing it.
7. Releasing an instance removes its links, rules and announcements before the host reaches another tenant.
8. Losing one uplink keeps the host reachable. Losing both withdraws the host's addresses and its default, and the bindings show the sessions down.
9. Sites without public pools behave as before, and existing FNN tests pass unchanged.

## 5. Alternatives Considered

**Public VPC prefixes.** Available today and unchanged. Every instance address is on the internet, every host needs public space, and no address outlives an instance.

**A central NAT gateway or edge appliance.** One place to size and make redundant, a hairpin for every host's traffic, and translation state that resets when it fails. Consumers can build this today on routing profiles. The one case that needs a single shared address is covered as an option in the load-balancer design.

**Separate objects per use: public IP, egress, load balancer.** Easier to read in an API listing, but three datapaths to validate and three sets of rules for the same DPU resources. One binding with three kinds gives one place to check conflicts, such as rule order, and lets a consumer build its own products on the same primitive.

**Expose raw NAT rules on the internet link.** The smallest API, but every rule would need the same checks as a binding to keep tenants from translating addresses they do not own, and conflicts between rules would be the tenant's problem.

**Translate on the VXLAN path and reach the border through EVPN.** One internet VRF on the border and no leaf sub-interfaces, but HBN translates only on uplink interfaces, and the border would carry every tenant's translation state.

**Put the internet link and public routes in EVPN.** Simpler leaf configuration, but every DPU in the VPC would learn the default through whichever host has a link.

**Host BGP with a public /32.** Available today. The profile allows a public range, the instance interface narrows it, and community 65100:02 moves the route from EVPN to the underlay, so a tenant can move a /32 between instances by moving the announcement. The host holds the public address itself, so there is no translation and no backend with only a private address. Every host needs a BGP speaker, and the profile must accept leak communities. Nothing assigns an address to one tenant: the allowed range belongs to the routing profile, so two VPCs on one profile can announce the same /32 and the underlay spreads traffic between them, unless the operator gives each tenant its own profile and range. A `PublicIp` is reserved by one tenant and announced only by the DPU that Core picked.

**A NAT function as an extension service in a service-VPC slot.** A consumer can run a workload on the DPU and attach it to the VPC's VRF through a slot. NICo creates no chain for a slot, so an external controller wires it. The slot is a /31 into the VRF, so the function reaches outside only through the VRF's routes: the host gets no path to the leaf of its own, and the public routes travel in EVPN. It also adds a second datapath, with its own scalable functions, offload path, upgrades and failure behavior, for what HBN already does on the uplink. Slots are unavailable on sites with `site_global_vpc_vni` and ignored on BF4 Astra. The bindings in this design are HBN configuration on the chain DPF sets up today. The only change on that chain is [#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796), which marks the uplinks so HBN accepts translation rules on them.

**Translate on the host.** The host is the tenant's, so the translation and its filtering could be bypassed.

## 6. Relationship to Other Work

- **[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).** The tracking issue. This document covers its public IP, internet egress and routable-addressing items, and defines the primitive the load-balancer design builds on.
- **[#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796).** HBN uplink marking in NICo's DPF flavor, a prerequisite for translation on `p0_if` and `p1_if` sub-interfaces. Merged.
- **[#9307](https://github.com/dsx-ai-factory/infra-controller/pull/9307) and `SitePrefixRoutingScope`.** Not needed by this design (section 3.12).
- **Service-VPC slots.** The precedent for a fixed per-DPU inventory, /31 link prefixes and complete-replacement observations.
- **VPC load balancers and shared NAT gateway.** Builds on listener bindings and `whileHealthy`.
- **VPC interconnect.** Independent. Private connections terminate on the border pair, and the DPUs only import one route target per attachment. Where both are configured, the pools and link plan here must not overlap its link prefix (section 3.1).

## 7. Open Questions

1. **Binding granularity.** One binding object with three kinds, as proposed, or separate objects per kind with the same datapath underneath?
2. **Link addressing.** A per-leaf plan, as proposed, or BGP unnumbered over IPv6 link-local, which the DPU's underlay sessions already use and which needs no plan, if HBN translates on a sub-interface without an IPv4 address?
3. **Security group requirement.** Should a binding require an effective security group on its instance, or should the site choose?
4. **Connection-tracking budget.** What per-host budget should the flavor set, and should Core cap bindings per host to match (V4)?
5. **Tenant-owned blocks.** Should a tenant's registered block become a public pool scoped to that tenant, and should that reuse the REST IP block's `Public` routing type?
6. **IPv6.** Public IPv6 needs no translation, so it is mostly a routing and security-group design. Its own document?
7. **Profiles with a default route.** Links are refused in VPCs whose profile brings a default, because one routing table cannot send private destinations to the profile's gateway and the rest to the leaf. Is that acceptable for v1, or should a later version route by source, if HBN supports it on the DPU?
