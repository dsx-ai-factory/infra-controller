# VPC Public IPs and Internet Egress

## Software Design Document

Statements about current behavior describe `main` at commit `348bb003924d4dca35755f9477054b05b220c8eb`.

Requirement: [#10319](https://github.com/dsx-ai-factory/infra-controller/issues/10319), split out of [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).

## Summary

A tenant in an FNN VPC cannot ask NICo for a public address on an instance or for internet egress. Today that takes a gateway the operator builds by hand and imports through a routing profile, or a public VPC prefix, which spends a public address on every instance and ties each address to one instance's lifetime. This design makes both NICo objects, translated on DPUs that NICo configures.

- A `PublicIp` is one public address reserved in one VPC. It can name a target instance, and it then translates 1:1 to that instance's address in the VPC. Without a target it is a reservation.
- The site chooses where public IPs are translated with `public_ip_placement`. With `gw`, the default, the GW DPUs (gateway DPUs) of the VPC's GW group translate them on the VPC's internet slot and announce them to the border over the slot's BGP session. A VPC's internet slot is on one group whose GW DPUs list internet slots, and a GW DPU carries at most `gw_max_vpcs_per_dpu` VPCs and `gw_max_nat_rules_per_dpu` NAT rules. With `tray`, the DPU in front of the target instance translates them on an internet link toward the leaf.
- Internet egress for instances without a public IP is a `NatGateway`. A gateway without an address is distributed egress: each tray DPU translates its own instance to an egress address of its own. A gateway with an address, and load balancing, are separate objects described in `vpc-load-balancer.md`.
- In tray placement the DPU reaches the internet over a VLAN sub-interface of one uplink, in the VPC's VRF, with an eBGP session to an internet VRF on the leaf. The link, the public /32s and the leaf's default never enter the VPC's routes in EVPN, so nothing a host does on the internet is visible to any other DPU.
- A public IP is `pending`, `ready`, `error` or `deleting`, with a message that gives the reason. It is `ready` when every DPU that renders it reports its rules staged in hardware. A deleted public IP reads `deleting` until those DPUs dropped it. Its address is held from other VPCs until they dropped it and a reuse delay passed.

## 1. Introduction

An instance in an FNN VPC usually has a private address. NICo gives it no way to be reached on a public address and no way to reach the internet, unless the VPC's routing profile imports a default route from a gateway the site built by hand. The tenant connectivity guide says so directly: creating an FNN VPC "does not provision a public IP, NAT gateway, VPN endpoint, or SSH bastion".

An instance can be reachable today if its VPC prefix is itself public space and the network team routes it. That puts every instance address on the internet, ties the public address to the instance's lifetime, and spends public space on every instance address whether it needs one or not.

The discussion on [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) settled that a public IP is per address, in the sense of an AWS elastic IP: one public address mapped 1:1 to one private address on one interface. It also raised where NICo's part ends. The maintainers' position was that NICo provides primitives, such as anycast through host BGP, and consumers build products such as NAT gateways and load balancers on them.

This design answers that with the DPU. Translation for a bare-metal host runs on a DPU that NICo configures: a GW DPU that carries the VPC next to the border, or the DPU in front of the host. Consumers can run their own workloads on a DPU as extension services, but only NICo configures HBN, the uplinks and what the DPU announces to its neighbors, and translation needs all three. On a DPU platform the translation itself is therefore the primitive. What a consumer builds on top, such as which instances get an address, how they scale, or their DNS names, stays with the consumer.

### 1.1 Purpose

To give a tenant a public address and an internet path without a hand-built gateway, the design adds:

1. An operator-defined public address pool, `public_ip_pool`.
2. A tenant `PublicIp` object: one address in one VPC, with an optional target instance.
3. Two placements for the translation, chosen per site: the GW DPUs or the target instance's own DPU.
4. Internet egress as a `NatGateway` without an address: one egress address per tray DPU and VPC.
5. The tray datapath: an internet link per DPU and VPC, translation rules on it, and the routing rules that keep it on the host.
6. A lifecycle driven by what the DPUs report, shared with the other GW objects.

Everything is additive. A site with no GW DPUs and no `[tray_internet]` section sees no change.

### 1.2 Definitions

- **Public pool.** `public_ip_pool`, the IPv4 range a public IP created without an address is taken from.
- **Public IP.** One public address reserved in one VPC. It outlives its target instance unless it was created with `release_with_instance`.
- **Target instance.** The instance a public IP translates to. The private side is the IPv4 address of the instance's interface in the VPC, the physical interface first when the instance has several there.
- **Placement.** Which DPU translates public IPs: `gw` or `tray`.
- **GW DPU (gateway DPU).** The DPU of a server that runs no tenant instance, listed in `[[gw_dpus]]`. NICo configures it through DPF and HBN like any other DPU. It carries each VPC of its group in the VPC's own routing instance and runs the services that need a fixed address or a session with something outside the site: public IPs in GW placement, NAT gateways with an address, and interconnects.
- **GW group.** The GW DPUs that share a `group` name in `[[gw_dpus]]`, typically two. They back each other up. A group serves internet traffic when its GW DPUs list internet slots, and interconnect traffic when they list interconnect slots. A VPC holds at most one group per function, and the same group may serve both. Only the GW DPUs of a VPC's groups render it. The VPC's internet group and interconnect group hold those slots, and in this document the VPC's group is its internet group.
- **Internet slot.** A VLAN sub-interface of a GW DPU's uplink toward the border, listed in site configuration and assigned to one VPC. A VPC with a public IP in GW placement or a NAT gateway with an address holds one on every GW DPU of its group.
- **Internet link.** A VLAN sub-interface of a tray DPU's uplink, in the VPC's VRF, with an eBGP session to the leaf's internet VRF. A DPU has one for each VPC of its instance that needs one.
- **Internet VRF.** A VRF on each tray-facing leaf that holds the internet links of its tray ports and reaches the internet through the site's border.
- **Egress address.** The address a tray DPU translates its instance to in a VPC with distributed egress, from `[tray_internet] egress_pool`.

### 1.3 Scope

In scope: IPv4, the `PublicIp` object with both placements, distributed egress, and the tray internet link.

An internet link renders in an FNN VPC's routing instance on a DPU that carries the instance, and never while the host is on the admin network. Translation needs the DPU's HBN uplinks marked for it. [#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796) marks them in NICo's DPF flavors.

Out of scope: IPv6 translation (open question 6), tenant-owned public blocks (open question 5), hosts without a DPU, and the load balancer and the NAT gateway with an address of its own, which `vpc-load-balancer.md` covers. Reaching a public IP of a VPC from inside that VPC is not supported in v1, and instances in the same VPC use each other's private addresses. A public IP with an IPv6 address is accepted and, once it has a target, stays `pending` with the message "only IPv4 public IPs are rendered".

#### 1.3.1 Assumptions, Constraints, Dependencies

- HBN translates only on uplink interfaces and their sub-interfaces, and only when the uplink is marked as an HBN uplink. [#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796) added that marking to NICo's DPF flavor.
- HBN matches the rules of an ACL in index order. The 1:1 rules are numbered from 1 and the port-translation rules from 60000, so an instance with a public IP leaves with it.
- HBN does not reverse a destination translation from connection state. A public IP is therefore a pair of stateless rules: one for the destination on the way in, one for the source on the way out.
- HBN gives every 1:1 translation the same priority. An instance that is a backend of a load balancer in a VPC cannot also be the target of a public IP in that VPC, because the public IP's rule would take the load balancer's replies.
- HBN's port translation keeps its state in one connection-tracking zone for the whole DPU, so two VPCs with the same private addresses could take each other's translation. Core never sends a DPU port translation for a VPC that overlaps another VPC on it (section 3.4). The stateless 1:1 rules are bound to the VPC's own sub-interface and are not affected.
- NVUE applies NAT rules that HBN's hardware layer can still refuse. The agent reads HBN's outcome after each apply that changes the NAT rules, reports it, and stops rendering a rule set HBN refused.
- For tray placement, each tray-facing leaf carries the VLANs of `[tray_internet] vlans` on its tray ports, in the internet VRF, with eBGP toward the DPU. NICo does not configure the leaf. A site whose leaves cannot carry that keeps `public_ip_placement = "gw"`.
- The site's border gives the internet VRF a default route and routes the public pool and the egress pool toward the site.
- For GW placement, the border runs an eBGP session on every internet slot, sends the GW DPU the site's default route on it and accepts the /32s the GW DPU announces. NICo does not configure the border.
- `[[gw_dpus]]` needs `site_global_vpc_vni` unset, because a GW DPU keeps its VPCs apart by VNI.

## 2. System Architecture

### 2.1 Where Each Service Lives

Two kinds of DPU do the work. A tray DPU is the DPU in front of a tenant host, and what it renders serves only its own host. A GW DPU, or gateway DPU, is the DPU of a server that runs no tenant instance, whose uplinks carry operator-provisioned VLAN slots to the border and to customer routers. It holds a copy of each VPC of its group, so to the VPC's tray DPUs it is one more VTEP of the VPC, and the services that need one fixed address or a session with something outside the site run there. GW DPUs come in groups, typically two, so one carries on when the other fails.

The sibling designs for [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) draw the same placement. The focused boxes carry public IPs in both placements and distributed egress.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    hosts["Tenant hosts<br/>bastion-1, db-1, web-1 to web-3"]
    dpu["Each host's own DPU<br/>public IPs (tray placement), distributed egress,<br/>load-balancer listeners"]
    gw["GW DPUs<br/>public IPs (GW placement), NAT gateway<br/>with an address, interconnects"]
    leaf["Leaf internet VRF"]
    border["Border"]
    inet(("Internet"))
    office["Customer router"]
    hosts --> dpu
    dpu -->|"internet link, eBGP"| leaf
    dpu <-->|"EVPN"| gw
    gw -->|"internet slot"| border
    gw <-->|"interconnect slot, eBGP"| office
    leaf --> border
    border --> inet
    classDef focus stroke-width:3px
    class dpu,gw focus
```

### 2.2 The Two Placements

```mermaid
flowchart TB
    subgraph gwp["public_ip_placement = gw (default)"]
        e1["Host"] --> e2["Host's DPU"]
        e2 -->|"EVPN, VPC route target"| e3["GW DPUs<br/>1:1 rules on the<br/>VPC's internet slot"]
        e3 --> e4["Border"]
    end
    subgraph trayp["public_ip_placement = tray"]
        t1["Host"] --> t2["Host's DPU<br/>1:1 rules on the<br/>VPC's internet link"]
        t2 -->|"VLAN sub-interface, eBGP"| t3["Leaf internet VRF"]
        t3 --> t4["Border"]
    end
    e4 ~~~ t1
```

The same `PublicIp` object, rendered in one of two places:

| | GW placement | Tray placement |
|---|---|---|
| Who translates | Every GW DPU of the VPC's GW group. | The DPU that carries the target instance's physical interface. |
| Where | The VPC's internet slot, in the VPC's routing instance on the GW DPU. | The DPU's internet link for the VPC, in the VPC's VRF. |
| Path | Host DPU, EVPN, GW DPU, border. The GW DPU exports the slot's routes, such as `0.0.0.0/0`, to the VPC's other DPUs. | Host DPU, leaf, border. |
| How the address reaches the DPU | Every GW DPU of the group announces each public /32 to the border on the VPC's slot. The standby's announcement has a longer AS path, so the border sends inbound traffic to the preferred GW DPU. | The DPU announces each public /32 to the leaf over eBGP. |
| What the site provisions | GW DPUs in groups, and per GW DPU a list of slots with a matching sub-interface and BGP session on the border. | An internet VRF on the tray-facing leaves, a VLAN list and a /31 pool. |
| Limits | One internet slot per VPC on every GW DPU of its group, at most `gw_max_vpcs_per_dpu` VPCs and `gw_max_nat_rules_per_dpu` NAT rules on a GW DPU. A VPC that shares address space with another VPC gets no slot. | One link per VPC of the instance, up to the length of `vlans`. |
| Ready when | Every GW DPU of the VPC's group reports the rules staged. | The instance's DPU reports the rules staged. |

GW placement needs nothing from the leaves and is the default. Tray placement keeps the translation on the host's own DPU: each DPU holds only its own host's rules, and traffic goes from the host's leaf to the border without crossing another DPU.

Two other places could host the function, and neither is configured by NICo:

- **The tenant's host.** Host BGP can announce a public /32 today. The tenant controls it, the host holds the public address itself, and nothing ties an address to one tenant, because the allowed prefixes belong to the routing profile (section 5).
- **An extension service on the DPU.** A consumer can run a workload on the DPU and attach it to a VPC through a service-VPC slot. The slot is a /31 into the VPC's VRF, so the function reaches outside only through that VRF's routes. It can translate, but it cannot give the host its own path to the leaf or keep public routes out of EVPN. Those are HBN configuration on the uplinks.

### 2.3 The Running Example

The VPC service designs use one tenant, `acme`:

- VPC `prod`, prefix `10.20.0.0/16`, VNI 2024501. VPC `analytics`, `10.30.0.0/16`, VNI 2024502, is peered with it.
- `bastion-1` has `10.20.1.5` on its physical interface. The tenant creates public IP `203.0.113.25` with `bastion-1` as its target.
- `db-1` has `10.20.1.20` and no public IP. `prod` has a NAT gateway without an address for `10.20.1.0/24`, so db-1's DPU gets an egress address, `203.0.113.129`, and bastion-1's DPU gets `203.0.113.128`.
- `batch-1` has `10.20.2.7` and leaves through NAT gateway `acme-egress`, which has the address `203.0.113.50` and covers `10.20.2.0/24` (`vpc-load-balancer.md`).
- `web-1`, `web-2` and `web-3` (`10.20.1.11` to `.13`) serve HTTPS behind `203.0.113.40` (`vpc-load-balancer.md`).
- An office network, `172.16.0.0/16` behind AS 65010, connects to `prod` (the interconnect design).
- The site uses tray placement, and GW group `a` with GW DPUs `gw-a` and `gw-b`, which list internet and interconnect slots, so `a` serves both. `public_ip_pool` is `203.0.113.0/25`, `egress_pool` is `203.0.113.128/25`, `link_pool` is `100.127.0.0/24`, and the leaf's internet VRF has AS 65100.

End to end, bastion-1's public IP takes five steps:

1. **Request.** The tenant creates public IP `203.0.113.25` in `prod` with `bastion-1` as its target (section 3.2).
2. **Allocation.** Core gives bastion-1's DPU an internet link for `prod`: VLAN 2994 on `p0_if` and `100.127.0.0/31`, with the leaf on `.0` and the DPU on `.1`. The NAT gateway adds the egress address `203.0.113.128` to the same link. db-1's DPU gets VLAN 2994, `100.127.0.2/31` and `203.0.113.129`.
3. **Rendering.** bastion-1's DPU receives the `TrayInternetLink` below (section 3.8). The agent renders it as the sub-interface, rules 1 and 60000 to 60002, the leaf session and the EVPN exclusion of sections 3.5 and 3.6. db-1's link has no `public_ips`, and its `nat_gateway` translates `10.20.1.20/32` to `203.0.113.129`.
4. **Packets.** A client at `198.51.100.7` sends to `203.0.113.25:22`. bastion-1's DPU rewrites the destination to `10.20.1.5`, and the reply leaves as `203.0.113.25`. db-1 opens a connection from `10.20.1.20` to `198.51.100.7:443` and leaves as `203.0.113.129` with a translated port (section 3.7).
5. **Status.** The public IP reads `ready` once bastion-1's DPU reports an `applied_gw_config_version` equal to the version Core sends it, with `GW_OBJECT_STATE_READY` for the public IP (section 3.9).

The link of step 3, with ids left out:

```text
vpc_id: "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10"
vni: 2024501
slot { uplink: "p0_if" vlan_id: 2994 address: "100.127.0.1/31" gateway: "100.127.0.0" }
peer_asn: 65100
public_ips { public_address: "203.0.113.25" private_address: "10.20.1.5" }
nat_gateway { source_prefixes: "10.20.1.5/32" translate_address: "203.0.113.128" }
```

At a site with `public_ip_placement = "gw"`, step 2 takes an internet slot of `prod` on `gw-a` and on `gw-b`, such as VLAN 3001 with `198.51.100.1/31` toward the border at `198.51.100.0` on `gw-a` (section 3.1). Step 3 sends each of them the VPC's `GwVpc` with its own slot and the same mapping, the packets of step 4 cross the preferred GW DPU, and step 5 waits for both GW DPUs.

### 2.4 Layers

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 150}}}%%
flowchart TB
    subgraph objects["Tenant objects"]
        a1["PublicIp<br/>address, target instance"]
        a2["NatGateway<br/>without an address"]
        a3["LoadBalancer,<br/>NatGateway with an address"]
    end
    subgraph core["Core"]
        p["Placement"]
        s["Internet slot<br/>per VPC and<br/>GW DPU"]
        l["Internet link<br/>per VPC and<br/>tray DPU"]
        h["Address<br/>holds"]
    end
    subgraph dp["DPU datapath, rendered by the agent"]
        n["HBN: sub-interface, NAT rules,<br/>BGP session, EVPN exclusion"]
    end
    a1 --> p
    a2 --> l
    a3 --> p
    p --> s
    p --> l
    a1 --> h
    p ~~~ h
    s --> n
    l --> n
```

### 2.5 Component Breakdown

Each part copies a pattern NICo already has:

- **Objects**: `PublicIp` and `NatGateway` follow the network security group path: model in `api-model`, tables in `api-db`, RPCs in `forge.proto` with `internal_rbac_rules.rs` entries, and admin-cli.
- **Allocation**: an address comes from `public_ip_pool`, or from the request. A tray internet link takes the DPU's lowest free VLAN of a fixed list and the lowest free /31 of `link_pool`, like service-VPC slots take a fixed slot and a /31 `link_prefix`. An internet slot is taken from the configured list of each GW DPU in the VPC's group.
- **Rendering**: Core adds the DPU's internet links, or on a GW DPU its GW VPCs, to `ManagedHostNetworkConfigResponse`, with a version that identifies them. The agent renders them through NVUE next to the VPC's VRF.
- **Observation**: the agent reports in `DpuNetworkStatus` the version it applied and one status per object it renders. Core replaces the DPU's previous report with it.
- **Lifecycle**: one state controller per kind of object, all on the same pattern (section 3.9).

## 3. Detailed Design

### 3.1 Pools and Site Configuration

```toml
public_ip_pool = "203.0.113.0/25"
public_ip_placement = "tray"
internet_routing_profiles = ["EXTERNAL"]
public_address_reuse_delay = "5m"
gw_report_stale_after = "3m"
gw_max_vpcs_per_dpu = 20
gw_max_nat_rules_per_dpu = 360
gw_l3vni_vlans = { start = 1000, end = 1999 }

[tray_internet]
vlans = [2994, 2995, 2996, 2997]
link_pool = "100.127.0.0/24"
peer_asn = 65100
uplink = "p0_if"
egress_pool = "203.0.113.128/25"
```

`public_ip_pool` is optional. With it, a public IP created without an address gets the lowest free address of the pool. Core leaves out the pool's first and last address, every address a public IP, NAT gateway or load balancer holds, and every address on hold after a release. An empty pool returns `RESOURCE_EXHAUSTED`. Without the pool, every create has to supply the address.

`public_ip_placement` is `gw` or `tray`, and `gw` is the default. `tray` needs the `[tray_internet]` section. Core refuses to start with tray placement and no section, with an empty or repeated VLAN, a VLAN outside 1 to 4094, a `link_pool` that holds no /31, `peer_asn = 0`, an empty `uplink`, an `egress_pool` that overlaps `link_pool`, or a `link_pool` or `egress_pool` that overlaps `public_ip_pool`. The list has to leave out the VLANs the leaves reserve, which Core can't see. Cumulus Linux reserves 3725 to 4064 by default.

The three pools are site address space and stay out of every VPC. Core refuses to start when one of them overlaps a stored VPC prefix or network segment prefix, and `CreateVpcPrefix` refuses a prefix that overlaps one. A link's sub-interface is in the VPC's VRF, so with `link_pool = "10.20.1.0/24"` in a VPC that uses `10.20.1.0/24` the DPU could take an instance's address.

`internet_routing_profiles` lists the routing profiles whose VPCs can have an internet path, in either placement (section 3.5). Core refuses to start with a public pool, `[tray_internet]` or a GW DPU with internet slots and no `internet_routing_profiles`.

In `[tray_internet]`:

- `vlans` is the list the tray ports carry. A DPU takes the lowest free VLAN for each VPC that needs a link, so the list also caps how many VPCs of one instance can have a link. With four VLANs, an instance with interfaces in ten VPCs can have public IPs or egress in four of them.
- `link_pool` is carved into /31s. A link takes the lowest free /31 at the site. The leaf has the even address and the DPU the odd one.
- `peer_asn` is the AS of the leaf's internet VRF, the eBGP peer on every link.
- `uplink` is the DPU uplink the links are built on. It defaults to `p0_if`.
- `egress_pool` is optional. It holds the egress addresses of distributed egress (section 3.4).

GW placement uses `[[gw_dpus]]`:

```toml
[[gw_dpus]]
dpu_machine_id = "fm100ds6k1c0p4h3tq9bq8m2l5v7e0r1a3d5g7j9n2s4u6w8y0b2d4f6h8k"
group = "a"
internet_routes = ["0.0.0.0/0"]
border_asn = 65001

[[gw_dpus.internet_slots]]
uplink = "p0_if"
vlan_id = 3001
address = "198.51.100.1/31"
gateway = "198.51.100.0"

[gw_route_target]
asn = 65000
```

Each slot is a sub-interface the operator provisions once, with a matching sub-interface on the border. A VPC with a public IP holds one internet slot on every GW DPU of its group, in the VPC's routing instance there. The GW DPU peers with the border on the slot, with `border_asn` as the border's AS. It accepts exactly `internet_routes` from the border and exports what it learned to the VPC's other DPUs, so the VPC's hosts send outside traffic to the GW DPU. It holds no static route for them, so a GW DPU whose border session is down exports nothing. The export goes under the VPC's GW route target, `<gw_route_target.asn>:<vni>`, which a peered VPC never imports (section 3.3 of the interconnect design, [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)). Core refuses to start when `[[gw_dpus]]` lists a GW DPU and `[gw_route_target]` is absent. Toward the border the GW DPU announces the VPC's public /32s and gateway addresses, each through a static route that holds only while a tray DPU of the VPC is reachable (section 3.11.2 of `vpc-load-balancer.md`). Each VPC has its own slot, so only an announcement tells the border which slot holds an address. Core refuses to start when a GW DPU has internet slots and no `border_asn`, or a `border_asn` of 0. Core checks each slot when it is used: a VLAN from 1 to 4094, a gateway inside the slot's subnet that differs from the slot's address, and no VLAN twice on one uplink.

**GW groups.** Each `[[gw_dpus]]` entry has an optional `group`, a name of 1 to 32 letters, digits, `-` or `_`, and `default` when absent. GW DPUs with the same group back each other up, and a group is typically two GW DPUs. A group serves internet traffic when its GW DPUs list internet slots, and interconnect traffic when they list interconnect slots. Core refuses to start when the GW DPUs of one group list different slot kinds, and names the group.

A VPC holds at most one group per function, and the same group may serve both: its internet slot is on the GW DPUs of one group that serves internet traffic, its interconnect slots on those of one group that serves interconnects, and only those GW DPUs render it. For a VPC's internet slot, one GW DPU of the group is preferred and the others are standby: a standby exports the slot's routes with a longer AS path, so the VPC's DPUs send outside traffic to the preferred one while it is there (section 3.11 of `vpc-load-balancer.md`).

Core chooses a VPC's group for a function when the VPC takes its first slot of that kind. When the VPC's group for the other function serves this one too and has room, Core keeps the VPC there. Otherwise it takes the group with the fewest VPCs among those that serve the function, where every GW DPU carries fewer than `gw_max_vpcs_per_dpu` VPCs, has a free slot of the kind needed and, for internet slots, has room for the VPC's NAT rules under `gw_max_nat_rules_per_dpu`, the first by name among equals. The VPC stays on that group for the function until its last slot of that kind is released, and each slot assignment records the group it was taken in, so the VPC's group for a function is the one on its assignments of that kind.

Single-function groups are recommended. The agent applies a GW DPU's whole configuration as one NVUE revision. NAT rule churn therefore adds long applies that every VPC on the GW DPU waits behind, and a revision the GW DPU refuses holds back changes for all of them, interconnect VPCs included. With one group for each function, interconnect sessions stay off the GW DPUs that carry NAT rules.

`gw_max_vpcs_per_dpu` is a site setting from 1 to 1000 that bounds the routing instances one GW DPU carries. The default of 20 matches the number of routing instances the DPU software is validated for, and a site whose DPU software is validated for more raises it. When every group that serves the function has a GW DPU at that number, a create that needs a VPC's first slot of that kind is refused with `RESOURCE_EXHAUSTED`, and the message says a GW group must be added. When a group has room but one of its GW DPUs has no free slot, the create is refused with `FAILED_PRECONDITION`, "GW DPU fm100ds... has no free internet slot".

`gw_max_nat_rules_per_dpu` is a site setting from 1 to 10000 that bounds the NAT rules one GW DPU carries, 360 by default. The time the DPU software takes to apply a configuration grows with the number of NAT rules and the size of the rest of the configuration together, and the agent gives each apply a fixed time. The default keeps an apply well inside it, and a site raises the setting when its DPU software applies large rule sets faster, or when it keeps `gw_max_vpcs_per_dpu` low. A GW DPU counts two rules for each public IP of its VPCs in GW placement, and three for each source prefix of a NAT gateway with an address, one per protocol (section 3.10 of `vpc-load-balancer.md`). A gateway without source prefixes counts each private prefix of its VPC. Every GW DPU of a group carries the same rules. A create that adds rules to a VPC already on a group is refused with `RESOURCE_EXHAUSTED` when a GW DPU of the group would go over the setting, and the message names the GW DPU. The VPC stays on its group. A create for a VPC that holds no internet slot yet goes to a group with room, and is refused with `RESOURCE_EXHAUSTED` when no group has it. Lowering the setting below what a GW DPU carries removes nothing; it only refuses further rules there.

A site grows by adding a group: two more GW DPUs with their slots. Existing VPCs do not move. With groups `a` and `b` of two GW DPUs each, both listing internet slots only, and `gw_max_vpcs_per_dpu = 20`, the first VPC that needs GW DPUs goes to `a`, the second to `b`, and so on. The site carries 40 such VPCs, and the create for the 41st is refused until the operator adds group `c`. A site that sets no `group` has one group, `default`, and every GW DPU carries every VPC that uses GW DPUs, up to that number.

GW DPUs join and leave groups as section 3.1.1 of the interconnect design ([#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)) describes. A DPU added to a group takes slots for the group's VPCs when Core starts. A DPU that leaves keeps its slots until it reports or is fenced. Core refuses to start when a DPU that holds slots is configured under another group.

`public_address_reuse_delay` and `gw_report_stale_after` are described in sections 3.10 and 3.9. `gw_l3vni_vlans` is the range from which Core fixes the L3 VNI VLAN of each VPC on a GW DPU, as section 3.1 of the interconnect design ([#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)) describes.

### 3.2 Public IPs

```text
nico-admin-cli public-ip create --vpc-id 9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10 \
    --address 203.0.113.25/32 --name bastion-1 \
    --target-instance-id 4f8a7d21-0c3e-4b9a-a6f1-2d7e5c9b0a33
```

```json
{
  "id": "e0a4c2b9-1f7d-4a36-9b55-6d2e8c0f4a11",
  "config": {
    "vpc_id": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
    "address": "203.0.113.25/32",
    "target_instance_id": "4f8a7d21-0c3e-4b9a-a6f1-2d7e5c9b0a33",
    "release_with_instance": false
  },
  "status": { "state": "PUBLIC_IP_STATE_PENDING", "message": "" },
  "metadata": { "name": "bastion-1" }
}
```

`PublicIpCreationRequest` carries `tenant_organization_id`, `vpc_id`, `address`, an optional `target_instance_id`, `release_with_instance`, metadata and an optional `id`. Core refuses the create when:

1. The VPC does not exist or belongs to an organization other than `tenant_organization_id`.
2. The address is not a single host address in canonical form (/32, or /128 for IPv6).
3. The address is empty and the site has no `public_ip_pool`, or the pool has no free address (`RESOURCE_EXHAUSTED`).
4. The address is held by another public IP, a NAT gateway or a load balancer, or lies in `egress_pool` or `link_pool`. Two objects with one address would both be announced. The address `192.0.0.8` is refused too: the GW DPUs route NAT gateway addresses through it (section 3.11.2 of `vpc-load-balancer.md`).
5. Another VPC released the address a short while ago and its hold has not ended (section 3.10).
6. `release_with_instance` is set without a target.
7. In GW placement, the site has no GW DPU with internet slots, a GW DPU of the VPC's group has no free internet slot (`FAILED_PRECONDITION`), the VPC holds no internet slot yet and every group that serves internet traffic is at `gw_max_vpcs_per_dpu` (`RESOURCE_EXHAUSTED`), the public IP would take a GW DPU of the VPC's group over `gw_max_nat_rules_per_dpu` (`RESOURCE_EXHAUSTED`), the VPC is not an FNN VPC, or the VPC shares address space with another VPC. Every public IP of a VPC needs the VPC's slot, with or without a target.
8. The VPC's routing profile is not in `internet_routing_profiles`, or the VPC overrides its route-target imports (`FAILED_PRECONDITION`, section 3.5).

A public IP without a target is a reservation. It is `pending` with the message "not attached to an instance", for as long as the tenant keeps it.

There is no update. A public IP keeps its address, VPC and target for its lifetime. A tenant who wants the address on another instance deletes the public IP and creates it again in the same VPC. The create is accepted at once, and the new public IP stays `pending` until the DPUs that rendered the old one have dropped it (section 3.10).

### 3.3 Attaching to an Instance

A public IP with `target_instance_id` translates 1:1 between its address and the target's address in the VPC. All traffic to the public address goes to the private address, and traffic from the private address leaves as the public address.

The private side is not part of the request. Core takes the instance's interface on a network segment of the VPC, the physical interface first when the instance has several, and uses that interface's IPv4 address. An address of the instance on another interface in the same VPC has no translation from this public IP. While the instance has no IPv4 address in the VPC, the public IP is left out of the DPU's config and stays `pending`.

Core refuses a target when:

1. The instance does not exist, belongs to another organization, or has no interface in the public IP's VPC.
2. The instance is a backend of a load balancer in that VPC (section 1.3.1).
3. In tray placement, the instance has no DPU for its physical interface, the DPU has no free VLAN, or `link_pool` has no free /31 (`FAILED_PRECONDITION`).
4. Another public IP in the VPC already targets the instance. Both would translate the same private address, and only the first outbound rule would apply.

In tray placement the DPU that renders the public IP is the one that carries the instance's physical interface: the host's primary DPU, unless the interface names a device. The create allocates that DPU's internet link for the VPC, or keeps the one it has. The delete of the last public IP of the VPC that targets the instance releases the link, unless a load balancer or an egress address still uses it. A released link keeps its VLAN and /31 until the DPU drops it (section 3.10).

When an instance is deleted, the public IPs created with `release_with_instance` are deleted with it, and the instance's links are released. Other public IPs that name the instance stay with the tenant.

### 3.4 Internet Egress

```text
nico-admin-cli nat-gateway create --vpc-id 9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10
```

Egress for instances without a public IP is a `NatGateway`. A VPC can have several, each with its own `source_prefixes`, and a gateway without source prefixes is the VPC's only one (section 3.9 of `vpc-load-balancer.md`). A gateway created without an `address` is distributed egress: the DPU that carries the physical interface of each instance in the VPC translates that instance to an egress address of its own, with ports translated. It needs tray placement and `[tray_internet] egress_pool`, and Core refuses it otherwise. Both forms are refused in a VPC that `internet_routing_profiles` does not cover (section 3.5). A gateway with an address translates its source prefixes to that address on the GW DPUs of the VPC's group, and `vpc-load-balancer.md` covers it.

Core keeps each DPU's egress addresses in step with the VPCs of its instance every time the DPU asks for its network config, so gateways and instances can come and go in any order. For each VPC of the instance with distributed egress, the DPU gets an internet link, if it has none for that VPC, and the lowest free address of `egress_pool`. When the gateway is deleted or the instance leaves the VPC, the address is taken back and put on hold (section 3.10).

`source_prefixes` limits a gateway to IPv4 prefixes inside the VPC's private prefixes. The prefixes of two gateways of a VPC never overlap. An instance whose address is outside the prefixes of every distributed gateway gets no egress address.

The DPU translates TCP, UDP and ICMP from its instance's address to the egress address, with source ports from 1024 to 65535. NVUE treats a source translation without a port range as static and refuses a prefix source, so the ICMP rule carries the range too. The rules are numbered from 60000, after the 1:1 rules, so an instance with a public IP keeps leaving with it.

One address per DPU and VPC is the price of keeping translation state on the host: replies come back to the DPU that holds the connection. A VPC that needs one address for all its hosts uses a gateway with an address.

Port translation and overlapping VPCs do not mix on one DPU (section 1.3.1). Core refuses a distributed gateway for a VPC when an instance in it also has an interface in another VPC with overlapping prefixes. Core repeats the check on every config it builds. When it fails, Core leaves the port translation out for that DPU and the gateway reads `error` with the message "DPU fm100ds...: port translation is off on this DPU: the VPC's address space overlaps another VPC that is translated on the same DPU". Public IPs on the same link stay.

A distributed gateway reads:

- `pending`, "no instance of the VPC needs it yet", with no time limit, while no DPU has an egress address for the VPC.
- `ready`, when every DPU with an egress address for the VPC reports the rules staged.
- `error`, "no internet link or egress address left for DPU fm100ds...", when a DPU needs an address and the site has none. Core tries again with that DPU's next request.

### 3.5 The Internet Link

In tray placement, for each VPC of its instance with a public IP, an egress address or a load-balancer backend, the DPU gets one sub-interface on the configured uplink, in the VPC's VRF, with a /31 and an eBGP session to the leaf.

Core allocates the link: the DPU's lowest free VLAN of `vlans` and the lowest free /31 of `link_pool` at the site. bastion-1's DPU gets VLAN 2994 and `100.127.0.0/31`, with the leaf on `100.127.0.0` and the DPU on `100.127.0.1`. db-1's DPU gets VLAN 2994 and `100.127.0.2/31`.

NICo does not configure the leaf. For each link, the tray port's sub-interface for the VLAN is in the internet VRF with the even address of the link's /31, and the leaf peers with the odd address. An example of the leaf side of bastion-1's link:

```text
interface swp12.2994
 vrf internet
 ip address 100.127.0.0/31
!
ip prefix-list FROM-TRAYS seq 10 permit 203.0.113.0/24 ge 32
ip prefix-list TO-TRAYS seq 10 permit 0.0.0.0/0
!
router bgp 65100 vrf internet
 neighbor 100.127.0.1 remote-as external
 address-family ipv4 unicast
  neighbor 100.127.0.1 prefix-list FROM-TRAYS in
  neighbor 100.127.0.1 prefix-list TO-TRAYS out
 exit-address-family
```

Open question 2 asks whether BGP unnumbered, which the DPU's underlay sessions already use, should replace the /31 pool.

On bastion-1's DPU, the agent renders the sub-interface and its rules through NVUE:

```yaml
interface:
  p0_if.2994:
    type: sub
    base-interface: p0_if
    vlan: 2994
    ip:
      address:
        100.127.0.1/31: {}
      vrf: vpc_2024501
    acl:
      pubip_dnat_2024501: { inbound: {} }
      pubip_snat_2024501: { outbound: {} }
acl:
  pubip_dnat_2024501:
    type: ipv4
    rule:
      '1':
        match: { ip: { dest-ip: 203.0.113.25/32 } }
        action: { dest-nat: { translate-ip: { 10.20.1.5: {} } } }
  pubip_snat_2024501:
    type: ipv4
    rule:
      '1':
        match: { ip: { source-ip: 10.20.1.5/32 } }
        action: { source-nat: { translate-ip: { 203.0.113.25: {} } } }
      '60000':
        match: { ip: { source-ip: 10.20.1.5/32, protocol: tcp } }
        action: { source-nat: { translate-ip: { 203.0.113.128: {} }, translate-port: { 1024-65535: {} } } }
      '60001':
        match: { ip: { source-ip: 10.20.1.5/32, protocol: udp } }
        action: { source-nat: { translate-ip: { 203.0.113.128: {} }, translate-port: { 1024-65535: {} } } }
      '60002':
        match: { ip: { source-ip: 10.20.1.5/32, protocol: icmp } }
        action: { source-nat: { translate-ip: { 203.0.113.128: {} }, translate-port: { 1024-65535: {} } } }
system:
  reflexive-acl:
    enable: on
  nat:
    enable: on
    mode: dynamic
```

Rule 1 in each ACL is bastion-1's public IP. Rules 60000 to 60002 are the VPC's distributed egress on this DPU. They match the same source as rule 1 and come after it, so bastion-1 leaves as `203.0.113.25`. db-1's DPU has no public IP, so its link carries only the outbound ACL with the three egress rules to `203.0.113.129`. A DPU with a link enables reflexive ACLs and runs NAT in dynamic mode, which port translation needs.

In the VPC's BGP instance on the DPU:

- The leaf is a numbered neighbor at the link's even address with `remote-as` set to `peer_asn`.
- Inbound, route map `tray_internet_from_leaf` accepts only `0.0.0.0/0`, exactly, sets local preference 200 on it and removes its communities. Local preference 200 makes it win over another default in the VRF, such as one leaked from the underlay. There is no static default: if the session drops, the leaf's default is withdrawn.
- Outbound, route map `tray_internet_public_<vni>` permits only this DPU's addresses for the VPC: each public /32, the egress /32, and the VIP of each load balancer the instance backs. Nothing learned from the host or from EVPN goes to the leaf.
- Each announced /32 is a blackhole static route in the VRF. The VRF redistributes static routes through the same route map, so only these /32s are redistributed and the site's null routes in the VRF stay local. Translated traffic never reaches the blackhole.

**VPCs that already have a default.** In a VPC whose routing profile imports a default from a gateway the site built, the leaf's default wins on the DPU with the link, and destinations that only the gateway's default reached would go to the leaf. In GW placement the VPC's DPUs would get two defaults in EVPN, the GW DPUs' and the gateway's, and BGP would pick between them. Core cannot see what an imported route target carries, so the operator lists the profiles that bring no such default in `internet_routing_profiles`. Core refuses a public IP or NAT gateway in a VPC whose profile is not listed, or that overrides its route-target imports. The check holds for the VPC's life: while it has a public IP or a NAT gateway, Core refuses a `ChangeVpcRoutingProfile` to a profile that is not listed and an `UpdateVpc` whose `routing_profile_overrides` set `route_target_imports` (`FAILED_PRECONDITION`). A lower local preference would not help, because a reply from a public IP has to leave through the link to be translated. Routing by source is later work.

### 3.6 What Stays on the Host

```mermaid
flowchart TB
    leaf["Leaf internet VRF"]
    vrf["bastion-1's DPU<br/>VRF prod"]
    others["Other DPUs<br/>of VPC prod"]
    peer["DPUs of the peered<br/>VPC analytics"]
    leaf -->|"0/0, local<br/>preference 200"| vrf
    vrf -->|"203.0.113.25/32<br/>203.0.113.128/32"| leaf
    vrf -->|"instance routes,<br/>as today"| others
    vrf -->|"instance routes,<br/>as today"| peer
    vrf -.->|"never: link /31, public<br/>/32s, leaf default"| others
    vrf -.->|"never"| peer
```

Nothing on the link is advertised into EVPN. The DPU's export to EVPN goes through the route map `dpu_to_evpn`, and one of its rules denies the IP-prefix routes in `DPU_TO_EVPN_DROP_PREFIX_LIST`. The agent fills that list with each link's /31, each public /32, each egress /32 and each load-balancer VIP on the DPU. What the leaf sends has the leaf's AS in its path, and `dpu_to_evpn` already drops it. A DPU without a link renders an empty list. The address of a NAT gateway with an address is not on a link and never enters EVPN. The VPC's tray DPUs keep its /32 to themselves and export only the NAT anchor `192.0.0.8/32` (section 3.11.2 of `vpc-load-balancer.md`).

If these leaked, every other DPU in `prod`, and every DPU of a peered VPC, would learn the leaf default through bastion-1 and send its internet traffic over bastion-1's link. Tray placement has no shared part because each host's internet path stays on its own DPU.

### 3.7 Packet Walks

In tray placement, bastion-1's DPU is the only hop that rewrites an address. The border and the leaf route the public address, and bastion-1 receives the packet on its private address.

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant C as Client<br/>198.51.100.7
    participant B as Border
    participant L as Leaf<br/>internet VRF
    participant D as bastion-1's DPU<br/>p0_if.2994
    participant H as bastion-1<br/>10.20.1.5
    C->>B: dst 203.0.113.25
    B->>L: dst 203.0.113.25
    L->>D: dst 203.0.113.25<br/>on VLAN 2994
    Note over D: inbound ACL, rule 1<br/>dst to 10.20.1.5
    D->>H: dst 10.20.1.5
    H->>D: src 10.20.1.5
    Note over D: outbound ACL, rule 1<br/>src to 203.0.113.25
    D->>L: src 203.0.113.25
    L->>B: src 203.0.113.25
    B->>C: src 203.0.113.25
```

Inbound to bastion-1, tray placement:

1. A client at `198.51.100.7` sends to `203.0.113.25:22`. The border and the leaf route it to `100.127.0.1`, bastion-1's DPU, which announced the /32.
2. On `p0_if.2994`, rule 1 of `pubip_dnat_2024501` rewrites the destination to `10.20.1.5`.
3. The VRF routes it to bastion-1's physical interface.
4. The reply from `10.20.1.5` matches rule 1 of `pubip_snat_2024501`, leaves as `203.0.113.25` and follows the leaf default out.

Outbound from db-1, with no public IP:

1. `10.20.1.20` opens a connection to `198.51.100.7:443`.
2. The VRF's best default is the leaf's, so the packet goes out db-1's internet link.
3. Rule 60000 rewrites the source to `203.0.113.129` and a port from 1024 to 65535, and HBN records the translation.
4. The reply arrives at the leaf for `203.0.113.129`, which only db-1's DPU announces, and HBN reverses the translation.

In GW placement, the same public IP is rule 1 on the VPC's internet slot on every GW DPU of the VPC's group. Both GW DPUs announce `203.0.113.25/32` to the border, and the border sends the packet to the preferred one, whose path is shorter. That GW DPU rewrites the destination and sends the packet to bastion-1's DPU over EVPN in the VPC's routing instance. The reply follows the slot route the GW DPUs exported, to the same GW DPU, which rewrites the source. The 1:1 rules keep no state, so either GW DPU can translate either direction, and connections survive a move from one to the other. Every tray DPU of the VPC drops `203.0.113.25` locally, so a packet a host sends to the address is dropped on its own DPU.

### 3.8 Network Config and Status

Core adds three things to `ManagedHostNetworkConfigResponse`: `gw_vpcs`, the VPCs a GW DPU carries, which are VPCs of its group only; `tray_internet_links`, the links a tray DPU renders for its own instance; and `gw_config_version`, which identifies whichever of the two the DPU has.

```protobuf
message TrayInternetLink {
  string vpc_id = 1;
  uint32 vni = 2;                         // the VPC's L3 VNI: the link goes into that routing instance
  GwSlotConfig slot = 3;                // uplink, VLAN, the DPU's address on the /31, the leaf's address
  uint32 peer_asn = 4;                    // AS of the leaf's internet VRF
  repeated PublicIpMapping public_ips = 5;
  NatGatewayRender nat_gateway = 6;       // distributed egress, rendered after the 1:1 rules
  repeated LoadBalancerRender load_balancers = 7;
}

message GwSlotConfig {
  string uplink = 1;                      // "p0_if"
  uint32 vlan_id = 2;
  string address = 3;                     // DPU side, CIDR
  string gateway = 4;                     // far end
  repeated string routes = 5;             // internet slots on a GW DPU
  optional uint32 border_asn = 6;         // internet slots on a GW DPU
}

message PublicIpMapping {
  common.PublicIpId id = 1;
  string public_address = 2;
  string private_address = 3;
}

message NatGatewayRender {
  string id = 1;
  repeated string source_prefixes = 2;    // on a tray: the instance's address as a /32
  string translate_address = 3;           // on a tray: the DPU's egress address
}
```

In GW placement Core also sends what section 3.11 of `vpc-load-balancer.md` needs. A `GwVpc` carries `standby_prepend`, the number of times this GW DPU prepends its ASN for the VPC, 0 on the preferred GW DPU, and `nat_anchor`. At a site with GW DPUs, a tray DPU's interface in an FNN VPC carries `vpc_nat_anchor`, which the DPU originates, and `vpc_gw_addresses`: the VPC's public IPs in GW placement and the addresses of its NAT gateways, which the DPU drops locally.

On a tray DPU, `gw_config_version` works as on a GW DPU (section 3.4 of [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)). Core keeps a number and a digest of the internet links and service links it sends, and raises the number when the digest changes. Any change to a public IP, an egress address or a load balancer on the DPU gives a new version, and no version is sent twice, even when the links return to an earlier state. It is separate from the host's network config version. A tray DPU without links still gets a version and reports against it. That is how Core learns the DPU dropped the links it had.

The agent reports in `DpuNetworkStatus` the version it applied, `applied_gw_config_version`, and one `GwObjectStatus` per object it renders:

```protobuf
enum GwObjectState {
  GW_OBJECT_STATE_UNSPECIFIED = 0;
  GW_OBJECT_STATE_PENDING = 1;          // rendered, HBN has not reported staging the NAT rules
  GW_OBJECT_STATE_READY = 2;            // NAT rules staged in hardware
  GW_OBJECT_STATE_ERROR = 3;            // HBN refused the NAT rules; the agent no longer renders them
}

message GwObjectStatus {
  GwObjectKind kind = 1;                // GW_OBJECT_KIND_PUBLIC_IP, GW_OBJECT_KIND_NAT_GATEWAY, ...
  string id = 2;
  GwObjectState state = 3;
  string message = 4;                     // HBN's error, or why the state is unknown
  optional bool backend_healthy = 5;      // load balancers and endpoint services only
  optional bool announced = 6;            // NAT gateways with an address, on GW DPUs only
}
```

Core stores a report only when `applied_gw_config_version` equals the version of the links it would send the DPU now, and ignores a status for an object the DPU does not render. A stored report replaces the DPU's previous one. HBN's outcome is one result for all NAT rules on the DPU, so every public IP and NAT gateway on a DPU reports the same state.

A DPU whose agent does not send `applied_gw_config_version` stores no report, and its public IPs stay `pending` with the message "DPU fm100ds... has not reported it yet".

### 3.9 Lifecycle

One controller pattern serves all six kinds of GW object: public IP, NAT gateway, load balancer, interconnect attachment, endpoint service and endpoint. Each has a state and a message with the reason. A public IP's states are `pending`, `ready`, `error` and `deleting`.

```mermaid
flowchart TB
    start(["created"]) --> pending["pending"]
    pending -->|"every rendering DPU<br/>reports ready"| ready["ready"]
    pending -->|"a DPU reports that<br/>HBN refused the rules"| error["error"]
    ready -->|"a DPU reports pending<br/>or has not reported yet"| pending
    error -->|"the DPU reports<br/>pending"| pending
    error -->|"the DPU reports<br/>ready"| ready
    pending -->|"deleted"| deleting["deleting"]
    ready -->|"deleted"| deleting
    error -->|"deleted"| deleting
    deleting -->|"every DPU dropped<br/>the address"| gone(["row removed"])
```

A DPU reports the version it applied and a status per object. A public IP is `ready` when every DPU that has to render it reported it `ready`: every GW DPU of the VPC's group in GW placement, the target instance's DPU in tray placement. An error from any of them wins. GW DPUs of other groups, including the VPC's interconnect group when that is another group, do not render the public IP and are not waited for, and a change to the public IP does not change the GW config or its version on them. The leaf session does not gate `ready`: a leaf or border outage is not a configuration problem.

What the tenant reads in `status`:

- No target: `pending`, "not attached to an instance". No time limit applies.
- Tray placement, before the DPU's first report: `pending`, "DPU fm100ds6k1c0p4h3tq9bq8m2l5v7e0r1a3d5g7j9n2s4u6w8y0b2d4f6h8k has not reported it yet".
- Tray placement, before the target's DPU has an internet link for the VPC: `pending`, "instance 4f8a7d21-0c3e-4b9a-a6f1-2d7e5c9b0a33 has no internet link on its DPU yet".
- Rules staged: `ready`, with an empty message.
- HBN refused the rules: `error`, "DPU fm100ds...: " followed by HBN's message.
- GW placement, after the GW DPUs were taken out of the site's configuration: `pending`, "the site has no GW DPU".
- `pending` for more than 5 minutes: still `pending`, and the message gains ", for longer than expected". `deleting` for more than 10 minutes reads the same way.
- The DPU went quiet: a DPU whose last report is older than `gw_report_stale_after` (default 3 minutes) does not change the state. A `ready` public IP stays `ready` and reads "not confirmed since 2026-12-20T09:14:05Z: DPU fm100ds... stopped reporting".
- Deleted: `deleting`, "waiting for DPU fm100ds... to drop 203.0.113.25".

Delete is accepted in every state. It marks the public IP, takes it out of every DPU's config and puts its address on hold. From that moment the public IP reads `deleting`, and a search for state `deleting` finds it. Once every DPU that rendered it applied a config without the address, the row is removed. A second delete of the same public IP returns it unchanged. A DPU that left the site is still waited for, until it reports or is fenced (section 3.10).

A VPC cannot be deleted while a public IP, NAT gateway or other GW object of it exists or is still being removed from its DPUs. Deleting the VPC frees its VNI, which must not go to another VPC while a DPU still renders this one.

### 3.10 Release and Address Reuse

Deleting a public IP, or taking an egress address off a link, frees the address in Core at once, while a DPU can still translate and announce it. A hold keeps the address away from other VPCs. The hold records the DPUs that rendered the address: the target instance's DPU for the VPC in tray placement, and the GW DPUs with an internet slot of the VPC, which are those of its group. The hold records each of them with its GW config version at the release, and a DPU leaves the hold when it reports an applied version above that one. The hold ends when no DPU is left on it and `public_address_reuse_delay` (default 5 minutes) has passed since the release.

Deletes and holds wait only for DPUs that have reported an applied GW config version at least once. An agent without the status fields renders no public IP, and waiting for it would keep every delete until the DPU is fenced. A new agent whose first report has not arrived yet drops the address with the next config it fetches, well inside `public_address_reuse_delay`.

While the hold lasts:

- A create by another VPC that supplies the address is refused with "address 203.0.113.25 was released a short while ago and cannot be taken yet".
- The pool skips the address.
- The VPC that had the address can take it again at once by naming it in the create, without the reuse delay. The new public IP is left out of every DPU's config until no DPU is left on the hold, and reads `pending`, "waiting for DPU fm100ds... to drop the address". Otherwise the old DPU and the new one could both announce and translate the address for a while.

A released internet link is held the same way. Its VLAN and /31 go to no other link until the DPU reports a version above the one at the release. Two links with one /31 would give the leaf's internet VRF two peers at one address. A released internet slot is held the same way: when a VPC no longer needs its slot, the slot on each GW DPU of the group goes to no other VPC until that GW DPU reports a version above the one at the release.

A DPU that never reports again stays on its holds until the operator records it fenced with `nico-admin-cli dpu fenced`, once it is powered off or its uplinks are shut (section 3.7 of [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)). Removing its machine from the site does not take it off a hold, because it may still announce the address. A fenced DPU can come back with the last configuration it applied, so it is reprovisioned before it returns, or kept off its uplinks until it has reported a config from Core.

On instance delete, Core releases the instance's links and deletes the public IPs created with `release_with_instance`. A host on the admin network renders no internet link, so the next tenant of the host starts without the previous tenant's links, rules and announcements.

### 3.11 Failure Behavior

| Event | Effect |
|---|---|
| The leaf session of a link drops | The leaf withdraws the DPU's /32s and the DPU loses the leaf's default. The host has no internet path through the link until the session returns. The link is on one uplink. Public IPs stay `ready`. |
| HBN refuses a rule set | The agent stops rendering the NAT rules on that DPU. Every public IP and NAT gateway on the DPU goes to `error` with HBN's message. Other hosts are unaffected. |
| Host or DPU powered off, or the agent stops | Reports stop. After `gw_report_stale_after` the DPU's public IPs keep their state and read "not confirmed since" with the time of the last report. |
| A DPU is removed from the site | Deleted objects, address holds and link holds keep waiting for it until it reports or the operator records it fenced. |
| A fenced DPU is powered on again | It can announce what it last applied until its agent applies a config from Core. It returns after reprovisioning, or with its uplinks shut until it has reported. |
| Public pool empty | Creating a public IP without an address is refused with `RESOURCE_EXHAUSTED`. |
| No free VLAN on the DPU, or `link_pool` empty | Creating a public IP with that target is refused with `FAILED_PRECONDITION`. |
| No egress address or link left for a DPU | The VPC's NAT gateway reads `error` and names the DPU. Core tries again with the DPU's next config request. |
| A GW DPU of the VPC's group has no free internet slot | In GW placement, creating a public IP in a VPC that has no internet slot yet is refused with `FAILED_PRECONDITION`. |
| Every group that serves internet traffic is at `gw_max_vpcs_per_dpu` | In GW placement, creating a public IP in a VPC that holds no internet slot is refused with `RESOURCE_EXHAUSTED` until a GW group is added. VPCs already placed are unaffected. |
| A GW DPU is at `gw_max_nat_rules_per_dpu` | In GW placement, a public IP or NAT gateway that adds rules to a VPC on that GW DPU's group is refused with `RESOURCE_EXHAUSTED`, naming the GW DPU. Existing rules stay, and a VPC that holds no internet slot goes to another group. |
| One GW DPU of a group fails | The other GW DPU of the group keeps translating the public IPs of the group's VPCs. The border uses its announcements once the failed GW DPU's are gone, and the VPCs whose preferred GW DPU failed send their outside traffic to the other one. The 1:1 rules keep no state, so open connections survive. A NAT gateway with an address fails over as section 3.11 of `vpc-load-balancer.md` describes. VPCs of other groups are unaffected. |
| A GW DPU refuses a revision, or applies slowly under NAT rule churn | Every VPC on that GW DPU waits for the next revision it applies, including interconnect VPCs when its group serves both functions (section 3.1). |

### 3.12 Routable Site Prefixes

[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) also asked for a routable site-prefix scope, drafted in [#9307](https://github.com/dsx-ai-factory/infra-controller/pull/9307). Public IPs do not need it. A public IP's address comes from `public_ip_pool` or from the request, and a VPC prefix that should itself be routable remains a matter for `SitePrefixRoutingScope`.

### 3.13 API Surface

```protobuf
message PublicIpConfig {
  common.VpcId vpc_id = 1;
  string address = 2;                                   // host address, /32 or /128
  optional common.InstanceId target_instance_id = 3;
  bool release_with_instance = 4;
}

message PublicIpStatus {
  PublicIpState state = 1;                              // PENDING, READY, ERROR, DELETING
  string message = 2;                                   // why it is not ready, or what it waits for
}

message PublicIp {
  common.PublicIpId id = 1;
  PublicIpConfig config = 2;
  PublicIpStatus status = 3;
  Metadata metadata = 4;
  string version = 5;
  google.protobuf.Timestamp created_at = 6;
  google.protobuf.Timestamp updated_at = 7;
}

message PublicIpCreationRequest {
  optional common.PublicIpId id = 1;
  common.VpcId vpc_id = 2;
  string address = 3;                                   // empty: lowest free address of public_ip_pool
  optional common.InstanceId target_instance_id = 4;
  Metadata metadata = 5;
  bool release_with_instance = 6;                       // needs a target
  string tenant_organization_id = 7;                    // must own the VPC and the target instance
}

message PublicIpSearchFilter {
  optional common.VpcId vpc_id = 1;
  optional common.InstanceId target_instance_id = 2;
  optional PublicIpState state = 3;
}
```

- RPCs: `CreatePublicIp`, `FindPublicIpIds`, `FindPublicIpsByIds` and `DeletePublicIp`, and `CreateNatGateway`, `FindNatGatewayIds`, `FindNatGatewaysByIds` and `DeleteNatGateway`. The public IP RPCs have `internal_rbac_rules.rs` entries for `ForgeAdminCLI` and `SiteAgent`, like the network security group RPCs.
- `DeletePublicIp` returns the public IP as it reads after the delete, in state `deleting`.
- `FindPublicIpsByIds` takes at least one id and at most `max_find_by_ids`.
- `NatGatewayCreationRequest` carries `vpc_id`, an optional `address`, `source_prefixes` and metadata. `NatGateway` has the same `config`, `status`, `metadata` and `version` shape as `PublicIp`.
- `MarkDpuFenced` records a DPU as fenced (section 3.7 of [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)) and has an entry for `ForgeAdminCLI` only.
- admin-cli: `public-ip create|show|delete`, `nat-gateway` with the same verbs, and `dpu fenced`. `public-ip show` filters by VPC, target instance and state.

### 3.14 Validation on Hardware

Each check belongs to the milestone that introduces the behavior:

- **V1.** HBN translates on a VLAN sub-interface of the uplink in a tenant VRF, both directions, with the 1:1 rules staged in hardware.
- **V2.** The 1:1 rules match before the port-translation rules on the same link.
- **V3.** Port translation of TCP, UDP and ICMP to the egress address, with replies returning to the DPU that holds the connection.
- **V4.** Losing the leaf session withdraws the /32s and the default, and the host has no internet path through the link until it returns.
- **V5.** No other DPU, in the VPC or in a peered VPC, learns a link prefix, a public /32, an egress /32 or the leaf default. No null route reaches the leaf, and none reaches EVPN except the NAT anchor `192.0.0.8/32`. A VRF without a link renders as before.
- **V6.** A rule set HBN refuses puts the DPU's public IPs in `error`, and the refused rules leave the DPU.
- **V7.** A deleted public IP reads `deleting` until its DPU dropped the address, and another VPC cannot take the address before the hold ends.
- **V8.** Public IPs in two VPCs of one instance translate independently on their own links.
- **V9.** In GW placement, a public IP is reachable through every GW DPU of its VPC's group, and is `ready` only when all of them report it.
- **V11.** In GW placement, the border learns each public /32 from every GW DPU of the VPC's group, the standby's with a longer AS path. A GW DPU that reaches no tray DPU of the VPC withdraws it, and a host of the VPC that sends to the address is dropped on its own DPU.
- **V10.** With two GW groups that list internet slots only, a VPC is rendered only on the GW DPUs of its group, and a change to it leaves the GW config version of the other group's DPUs unchanged.

### 3.15 Compatibility and Migration

Migrations add the `public_ips`, `tray_internet_links`, `gw_slot_assignments` and `public_address_holds` tables. The `nat_gateways` table comes with `vpc-load-balancer.md`. The network config and status fields are optional. An agent that does not know them renders no link and reports no version, so the public IPs on its DPU stay `pending`. `public_ip_pool`, `[tray_internet]` and `[[gw_dpus]]` are optional configuration, and so are `group` and `gw_max_vpcs_per_dpu`: a site that sets no `group` has one group, `default`. [#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796), already merged, is the only prerequisite in the DPU flavor.

### 3.16 Implementation Milestones

Each step is one or more pull requests. Each pull request touches at most two of the review domains in `AGENTS.md` and leaves the tree working on a site with no public pool, no GW DPUs and no `[tray_internet]` section.

1. This document.
2. Schema: every table the later steps use, so they need no migration of their own: public IPs, internet links, slot assignments, address holds, and each DPU's GW config version and object reports.
3. Core: `PublicIp`, pool allocation, RPCs, RBAC and admin-cli.
4. Core: site configuration, placement, slot and link allocation, and the network config fields. This milestone also brings what the interconnect and load balancer designs share: GW groups with `group`, `gw_max_vpcs_per_dpu` and `gw_max_nat_rules_per_dpu`, group placement per function, the startup check that a group's GW DPUs list the same slot kinds, joining and leaving a group, `GwVpc` with the L3 VNI VLAN from `gw_l3vni_vlans`, and the GW config version. `[gw_route_target]`, its startup checks, the GW route target on `GwVpc` and the extra import on the VPC's other DPUs follow in a pull request of their own before milestone 6, so no GW DPU renders a VPC without them. Another one before milestone 6 brings the order of a group's GW DPUs per VPC with `gw_standby_prepend`, and the NAT anchor with the VPC's public IPs in GW placement in the tray DPU's network config (section 3.11 of `vpc-load-balancer.md`), so a GW DPU announces a public /32 only while a tray DPU of the VPC is reachable.
5. Core: the shared lifecycle, storing what each DPU reports, address holds, `public_address_reuse_delay`, `gw_report_stale_after` and `dpu fenced`, which the interconnect and load balancer designs reuse. Checks V7, V9, V10. It comes before any DPU renders a public IP, so Core never hands out an address a DPU may still announce.
6. Agent: on a tray DPU the link, its rules, session, announcements and EVPN exclusion, and the anchor with a local /32 for each public IP in GW placement; on a GW DPU the GW VPC, its internet slot, the same rules, the border session with the standby prepend and the announced /32s; on both the status report. Golden files go under `crates/agent/templates/tests` like the existing FNN renderings. Checks V1, V4, V5, V6, V8, V11.
7. Agent and Core: distributed egress on the tray link. It needs the `NatGateway` object and is the same step as milestone 4 of `vpc-load-balancer.md`. Checks V2, V3.
8. REST: tenant endpoints under `/v2` for `PublicIp` and `NatGateway`, routed like VPC peering: `POST` and `GET` on `/v2/org/{org}/nico/public-ip`, `GET` and `DELETE` on `/v2/org/{org}/nico/public-ip/{publicIpId}`, and the same four under `nat-gateway` with `{natGatewayId}`. The list filters by `siteId`, `vpcId` and `status`, and there is no `PATCH` because neither object has an update. Each create and delete runs a site workflow, such as `CreatePublicIp`, that calls Core's RPC and waits for its answer, so REST refuses what Core refuses, with the matching HTTP status and Core's message. An inventory workflow, like `DiscoverVpcPeeringInventory`, copies each object's state and message from Core, so a tenant reads the same `pending`, `ready`, `error` or `deleting` and the same reason as through gRPC.

## 4. Technical Considerations

### 4.1 Security

The host is untrusted. Everything below is enforced on the DPU or in Core, which the tenant cannot configure.

- **What the DPU sends the leaf.** The outbound route map on the link permits only the /32s Core assigned to this DPU for the VPC. Nothing learned from the host is sent to the leaf.
- **What the DPU takes from the leaf.** Only `0.0.0.0/0`, exactly, with its communities removed.
- **What leaves the host.** The link's /31, the public and egress /32s and the leaf's default are kept out of EVPN (section 3.6), so one host's internet path is never another host's route.
- **Which instance a public IP reaches.** Core accepts a target only if the instance has an interface in the public IP's VPC, and the private side is always that interface's address. The request cannot name another private address.
- **An address moving between tenants.** A released address is held from other VPCs until every DPU that rendered it dropped it and the reuse delay passed (section 3.10).
- **Port translation across VPCs.** Core never sends a DPU port translation for a VPC that overlaps another VPC on it, and leaves it out if the overlap appears later (section 3.4).
- **Who can call the API.** The public IP RPCs are limited to `ForgeAdminCLI` and `SiteAgent` in `internal_rbac_rules.rs`.

### 4.2 Observability

Per public IP and NAT gateway: the state and the message, which names the DPU an object waits for, the DPU that refused it with HBN's message, or the DPU that stopped reporting and since when. Per DPU: the GW config version it applied and one status per object it renders. `public-ip show` filters by state, so an operator can list every public IP in `error` or `deleting`.

### 4.3 Scale

- Internet links per DPU: one per VPC of its instance that needs one, up to the length of `vlans`. Each link takes one /31 of `link_pool`.
- Rules per DPU: two per public IP and three per VPC with distributed egress. A tray DPU carries only its own instance's rules, so nothing on it grows with the size of the site. Rule indexes stay below 65535, the highest NVUE accepts.
- Egress addresses: one per tray DPU and VPC with distributed egress. About 4,000 hosts in one such VPC need a /20 of egress space.
- The leaf holds one /32 per public IP and per egress address on its ports.
- Core: a DPU's report writes only its time unless it applied a new version, so steady reports from every DPU cost one row update each. Building a DPU's GW config takes a few queries per VPC and per segment in use, whatever the number of public IPs.
- GW placement: a GW DPU carries at most `gw_max_vpcs_per_dpu` routing instances for GW VPCs, and every public IP of those VPCs up to `gw_max_nat_rules_per_dpu` NAT rules. The site's capacity for VPCs with an internet slot is `gw_max_vpcs_per_dpu` times the number of groups that serve internet traffic, and its GW public IP capacity at most half of `gw_max_nat_rules_per_dpu` times that number. A VPC with a public IP takes one internet slot on each GW DPU of its group, so the slots of a GW DPU need only cover the VPCs of one group.

### 4.4 Acceptance Criteria

1. A tenant creates a public IP with a target and reaches the instance from outside once the public IP is `ready`. Outbound traffic from that address leaves as the public IP.
2. In a VPC with distributed egress, an instance without a public IP reaches the internet as its DPU's egress address. Without a gateway, it gets no translation on the link.
3. No other DPU, in the VPC or a peered VPC, learns a link prefix, a public /32, an egress /32 or the leaf default.
4. A public IP without a target stays `pending` with "not attached to an instance" and is never reported late.
5. Deleting a public IP is accepted in every state. It reads `deleting` until its DPUs dropped the address, and the address is held from other VPCs until the reuse delay passed.
6. Deleting an instance releases its links and deletes the public IPs created with `release_with_instance`. A released link's /31 goes to no other DPU until the old DPU reports a config without it.
7. A VPC with a public IP or NAT gateway cannot be deleted.
8. Sites without a public pool, GW DPUs or `[tray_internet]` behave as before, and existing FNN tests pass unchanged.
9. In GW placement at a site with two GW groups that list internet slots only, VPCs that first need GW DPUs are placed on the groups alternately, and only the GW DPUs of a VPC's group render its public IPs. When every group is at `gw_max_vpcs_per_dpu`, a create for a further VPC is refused with `RESOURCE_EXHAUSTED`. With `gw_max_nat_rules_per_dpu = 4`, a VPC's second public IP is accepted and its third is refused with `RESOURCE_EXHAUSTED` naming a GW DPU of its group.
10. A supplied address that a NAT gateway or load balancer holds, that lies in `egress_pool` or `link_pool`, or that is `192.0.0.8`, is refused, and so is a second public IP that targets the same instance in one VPC.
11. A public IP deleted and created again in the same VPC for another instance stays `pending` until the old DPU reports a config without it, and only the new instance answers on the address afterwards.
12. A public IP or NAT gateway in a VPC whose routing profile is not in `internet_routing_profiles` is refused. Core refuses to start when a pool overlaps a VPC prefix. While the VPC has either, moving it to a profile that is not listed or overriding its route-target imports is refused.
13. A DPU that stops reporting keeps its address and link holds after its machine is removed from the site, until `dpu fenced` is run for it.
14. A create that names a VPC or target instance of another organization is refused. A delete waits for no DPU that has never reported an applied GW config version.
15. In GW placement with two GW DPUs in a group, a VPC's outside traffic goes to its preferred GW DPU, and to the other one while the preferred one is gone. The border learns each public /32 from both, and a public IP stays reachable through either.
16. Core refuses to start when the GW DPUs of one group list different slot kinds, and names the group.
17. At a site with group `a` listing internet slots only and group `b` listing interconnect slots only, a VPC with a public IP and an interconnect attachment holds its internet slot on `a` and its interconnect slots on `b`, and only `a`'s GW DPUs render its public IPs. When `a` lists interconnect slots too and has room, a VPC that took its internet slot on `a` first takes its interconnect slots on `a` as well.

## 5. Alternatives Considered

**Public VPC prefixes.** Available today and unchanged. Every instance address is on the internet, every host needs public space, and no address outlives an instance.

**One object with a kind field: one-to-one, listeners, source translation.** One primitive and one place to check conflicts. The three uses differ in what the object needs. A public IP is stateless, can sit reserved with no target, and is `ready` when every DPU that renders it is. Egress is bound to source prefixes of a VPC, keeps connection state, and is the only one of the three that overlapping VPCs constrain. A load balancer has listeners and a health check, and serves while one backend's DPU is `ready`. A NAT gateway with an address stays on the GW DPUs even when public IPs are placed on the trays. Separate `PublicIp`, `NatGateway` and `LoadBalancer` objects give each its own fields, refusals and readiness rule, on one shared lifecycle and one shared address hold.

**A separate attachment object between the public IP and the instance.** It would let an address move without being deleted. The public IP carries `target_instance_id` itself, so there is one object to create, read and delete, and a move is a delete and a create in the same VPC.

**The border routes the public pool to the GW DPUs.** No announcement and no border session. Each VPC has its own slot on a GW DPU, so a route for the pool cannot pick the slot of the VPC that holds an address, follow a public IP created a second ago, or move away from a GW DPU that failed.

**Only GW placement, or only tray placement.** GW placement works on any site with GW DPUs and asks nothing of the leaves, but every public IP of the site crosses a GW group. Tray placement keeps translation on the host's DPU, but needs an internet VRF on every tray-facing leaf. The site chooses.

**Expose raw NAT rules on the internet link.** The smallest API, but every rule would need the same checks as a public IP to keep tenants from translating addresses they do not own, and conflicts between rules would be the tenant's problem.

**Put the internet link and public routes in EVPN.** Simpler leaf configuration, but every DPU in the VPC would learn the default through whichever host has a link.

**Host BGP with a public /32.** Available today. The profile allows a public range, the instance interface narrows it, and community 65100:02 moves the route from EVPN to the underlay, so a tenant can move a /32 between instances by moving the announcement. The host holds the public address itself, so there is no translation and no backend with only a private address. Every host needs a BGP speaker, and the profile must accept leak communities. Nothing assigns an address to one tenant: the allowed range belongs to the routing profile, so two VPCs on one profile can announce the same /32 and the underlay spreads traffic between them, unless the operator gives each tenant its own profile and range. A `PublicIp` is held by one VPC and rendered only by the DPUs Core picked.

**A NAT function as an extension service in a service-VPC slot.** A consumer can run a workload on the DPU and attach it to the VPC's VRF through a slot. NICo creates no chain for a slot, so an external controller wires it. The slot is a /31 into the VRF, so the function reaches outside only through the VRF's routes: the host gets no path to the leaf of its own, and the public routes travel in EVPN. It also adds a second datapath, with its own scalable functions, offload path, upgrades and failure behavior, for what HBN already does on the uplink. Slots are unavailable on sites with `site_global_vpc_vni` and ignored on BF4 Astra. The rules in this design are HBN configuration on the chain DPF sets up today. The only change on that chain is [#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796), which marks the uplinks so HBN accepts translation rules on them.

**Translate on the host.** The host is the tenant's, so the translation and its filtering could be bypassed.

## 6. Relationship to Other Work

- **[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).** The tracking issue, for its public IP and internet egress items.
- **[#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796).** HBN uplink marking in NICo's DPF flavor, a prerequisite for translation on uplink sub-interfaces. Merged.
- **[#9307](https://github.com/dsx-ai-factory/infra-controller/pull/9307) and `SitePrefixRoutingScope`.** Not needed for public IPs (section 3.12).
- **Service-VPC slots.** The precedent for a fixed per-DPU inventory and /31 link prefixes.
- **VPC load balancers and the NAT gateway with an address (`vpc-load-balancer.md`).** A load balancer is rendered on the internet link of each backend's DPU, next to that DPU's public IPs, and shares the address hold and the lifecycle described here.
- **VPC interconnect.** Interconnect attachments hold interconnect slots on the GW DPUs of the VPC's interconnect group (section 3.1), which can be its internet group, and follow the same lifecycle.

## 7. Open Questions

1. **Object granularity.** Separate `PublicIp`, `NatGateway` and `LoadBalancer` objects, as proposed, or one object with a kind field?
2. **Link addressing.** A /31 per link from a site pool, as proposed, which the leaf side has to match, or BGP unnumbered over IPv6 link-local, which the DPU's underlay sessions already use and which needs no pool, if HBN translates on a sub-interface without an IPv4 address?
3. **Security group requirement.** Should a public IP require an effective security group on its target instance, or should the site choose?
4. **Connection-tracking budget.** What per-host budget should the flavor set for port-translated flows, and should Core cap egress per host to match?
5. **Tenant-owned blocks.** Should a tenant's registered block become a public pool scoped to that tenant, and should that reuse the REST IP block's `Public` routing type?
6. **IPv6.** Public IPv6 needs no translation, so it is mostly a routing and security-group design. Its own document?
7. **One uplink.** The link is built on one configured uplink. Should a DPU get a link per uplink, each with its own session, so that a leaf outage leaves the host a path?
8. **Traffic with no rule.** A host that no rule covers can still follow a default out of an internet link or slot, with its private source. The DPU should drop it there. Which HBN construct does that without touching the DPU's own sessions on the link: a closing rule in the outbound translation ACL, or a separate outbound ACL?

## 8. Later Work

- One object with a kind field, if open question 1 is answered that way.
- A VPC field that creates and removes the NAT gateway.
- Routing by source on the link, so a VPC can keep a profile's default next to its internet path, if HBN supports it on the DPU.
- A required security group on the target instance.
- An `internet` part in the instance status, joined to `configs_synced`.
- The state of each link's leaf session in the status.
- BFD, TTL security and a session password on the link's leaf session.
- A link per uplink, with the leaf port found from LLDP.
- Startup checks that the pools overlap no site prefix or anycast prefix.
- A check that a supplied address lies in an operator pool.
- Changing a public IP's target or metadata in place.
- Metrics for public IPs not `ready`, time to `ready` and pool use.
- Moving a VPC from one GW group to another.
