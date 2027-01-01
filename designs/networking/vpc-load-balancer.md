# VPC Load Balancing and Shared NAT Gateway

## Software Design Document

Statements about current behavior describe `main` at commit `348bb003924d4dca35755f9477054b05b220c8eb`.

Requirement: [#10951](https://github.com/dsx-ai-factory/infra-controller/issues/10951) for the load balancer and [#10319](https://github.com/dsx-ai-factory/infra-controller/issues/10319) for the NAT gateway, both split out of [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).

## Summary

A tenant cannot serve the internet from hosts that keep private addresses, and cannot give a VPC's instances outbound access from one stable address. NICo renders no address translation on any DPU today. Host BGP anycast makes every backend hold the public VIP itself and run its own BGP speaker, and a host whose application has failed keeps getting traffic until the tenant's own software withdraws the VIP. Outbound access needs public space on the hosts or a gateway the site built by hand.

- An internet-facing L4 load balancer is a `LoadBalancer` object: one VIP, up to 8 listeners, up to 64 backend instances of one VPC, and one health check.
- Each backend's own DPU translates the VIP to its backend, sends the replies back from the VIP, checks the backend, and announces the VIP to the leaf only while the check passes. The leaf spreads clients across the DPUs that announce the VIP. No device is shared between backends.
- A load balancer is `ready` while at least one backend's DPU has the rules staged and announces the VIP. With no healthy backend it reads `pending`, with the reason in its status message.
- Internal VIPs stay with host BGP anycast, which NICo already supports.
- A `NatGateway` gives a VPC outbound port translation. A VPC can have several, each for its own source prefixes. With an `address` the GW DPUs (gateway DPUs) of the VPC's GW group translate the gateway's prefixes to that one address. Without an `address` each tray DPU translates its own instance to an egress address of its own.
- Every GW DPU of the group renders a gateway with an address, and one of them is preferred for the VPC. The others are standby and take over when the preferred one is gone. A failover resets the VPC's open connections through the gateway, and new connections work once the routes have moved.

## 1. Introduction

Inside a VPC, NICo already provides the load-balancing primitive: a host runs a BGP speaker, announces an anycast VIP to its DPU, and the fabric spreads traffic across every host that announces it. This design leaves that unchanged.

The internet-facing case is different. A client sends to a public VIP, something has to translate the VIP to a backend's private address, the replies have to leave from the VIP, and a backend that is down has to stop receiving traffic. For a bare-metal backend that keeps a private address, translation has to happen on the DPU in front of it, and only NICo configures HBN and the uplinks there. A consumer has no way to add those rules through NICo's API.

On [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) the maintainers' position was that NICo provides primitives, host BGP anycast among them, and consumers build load balancers on them. Anycast is the right primitive for internal VIPs. It cannot serve a VIP from backends with private addresses, and it leaves health with the tenant's hosts (section 2.2). What a consumer needs there is translation and a health-conditional announcement on each backend's DPU, and only NICo can provide that. This design provides it as the `LoadBalancer` object.

### 1.1 Purpose

The outbound side has the same gap. An instance with a private address reaches the internet only when the VPC's routing profile imports a default route from a gateway the site built by hand, and nothing gives a VPC one source address that a partner can allow. Items 1 to 3 serve the public VIP, and items 4 and 5 serve outbound traffic.

1. Define the `LoadBalancer` object: its fields, its validation rules and its states.
2. Describe what a backend's DPU renders for it: listener rules, reply rules, the health check and the announcement.
3. Show how a controller keeps a load balancer in step with a changing backend set.
4. Define the `NatGateway` object and its two placements.
5. Describe how the GW DPUs of a group share a gateway with an address: which one carries a VPC, and what happens when it fails and returns.

### 1.2 Definitions

- **VIP.** The load balancer's `address`: a single IPv4 host address that clients reach.
- **Listener.** A protocol, TCP or UDP, a port on the VIP and the backend port it goes to. `TCP 443 to 8443` sends VIP port 443 to port 8443 on the backend.
- **Backend.** An instance in `backend_instance_ids`. Its DPU translates for it, checks it and announces the VIP for it.
- **Health check.** A TCP connect or an HTTP GET that the backend's DPU sends to its own backend on an interval, with a healthy and an unhealthy threshold.
- **Internet link.** A tray DPU's uplink sub-interface toward the leaf's internet VRF for one VPC, with an eBGP session to the leaf. The document `vpc-public-ip.md` defines it.
- **GW DPU (gateway DPU).** The DPU of a server that runs no tenant instance, listed in `[[gw_dpus]]`. NICo configures it through DPF and HBN like any other DPU. It carries each VPC of its group in the VPC's own routing instance and runs the services that need a fixed address or a session with something outside the site: public IPs in GW placement, NAT gateways with an address, and interconnects.
- **GW group.** The GW DPUs that share a `group` name in `[[gw_dpus]]`, typically two, which back each other up. A group serves internet traffic when its GW DPUs list internet slots, and interconnects when they list interconnect slots. A VPC holds at most one group per function. A NAT gateway with an address holds the VPC's internet slot on every GW DPU of the VPC's internet group, and only they render it.
- **Tray DPU.** A DPU in front of a tenant host. It carries the VPCs of its host's instance.
- **Preferred GW DPU.** The GW DPU of the group that carries a VPC's traffic through its gateways. Core picks it per VPC (section 3.11).
- **Standby GW DPU.** Every other GW DPU of the group. It renders the same gateways and announces the same routes with a longer AS path.

### 1.3 Scope

In scope: internet-facing IPv4 VIPs with TCP and UDP listeners, backends in the VIP's VPC, TCP and HTTP health checks, and the NAT gateway in both placements.

Out of scope: internal VIPs (host BGP anycast), SCTP listeners, TLS termination and anything above layer 4, session affinity, backends in other VPCs, and IPv6.

Hairpin traffic is out of scope too. Reaching a load balancer's VIP, or a NAT gateway's address, from an instance in the same VPC is not supported in this design. Instances in the same VPC reach each other on their private addresses.

#### 1.3.1 Assumptions, Constraints, Dependencies

- Load balancers need public IPs placed on the trays: `public_ip_placement = "tray"` with a `[tray_internet]` section. The document `vpc-public-ip.md` defines both, the internet link, and the hold on a released address.
- HBN one-to-one translation with port rewrite. HBN does not undo a destination translation from connection state, so each listener needs an explicit reply rule.
- HBN gives every one-to-one translation the same priority. A backend therefore cannot also be the target of a public IP in the same VPC (section 3.7).
- HBN keeps port translation state in one connection-tracking zone for the whole DPU. Core never places port translation for two VPCs with overlapping address space on one DPU (section 3.9).
- A NAT gateway with an `address` needs an FNN VPC, at least one GW DPU and an internet group with room for the VPC (section 3.10), whose internet slots carry a BGP session to the border. A NAT gateway without one needs tray placement and `[tray_internet] egress_pool`.
- NICo reserves `192.0.0.8/32`, the IPv4 dummy address of RFC 7600, as the NAT anchor at a site with GW DPUs (section 3.11.2). No VPC or network segment prefix, tenant site prefix, `internet_routes` entry other than the default, slot address, `site_fabric_prefixes` entry, public address, or public, link or egress pool may cover it.
- For a NAT gateway with an address, the border peers with every GW DPU of the group on the VPC's internet slot. It sends the GW DPU the site's `internet_routes`, accepts the VPC's gateway /32s from it, and chooses between two GW DPUs by AS-path length. NICo does not configure the border.
- The VPC's BGP instance on a DPU is rendered with `path-selection: multipath: aspath-ignore: on`, which is `bestpath as-path multipath-relax` in the routing daemon. Two paths are then used together only when their AS paths have the same length (section 3.11.1).
- The leaf's internet VRF does ECMP across tray ports with enough paths for the largest backend set (section 3.4).
- The leaves in front of backend trays run resilient hashing. The leaf's ECMP over the backends' announcements chooses the backend for each flow. Without resilient hashing, adding or removing a backend rehashes flows, so established connections to healthy backends can move and break. Resilient hashing is a leaf setting chosen at leaf commissioning, NICo does not configure it, and a site cannot assume it is on (section 3.4).

## 2. System Architecture

### 2.1 Where Each Service Lives

Two kinds of DPU do the work. A tray DPU is the DPU in front of a tenant host, and what it renders serves only its own host. A GW DPU, or gateway DPU, is the DPU of a server that runs no tenant instance, whose uplinks carry operator-provisioned VLAN slots to the border and to customer routers. It holds a copy of each VPC of its group, so to the VPC's tray DPUs it is one more VTEP of the VPC, and the services that need one fixed address or a session with something outside the site run there. GW DPUs come in groups, typically two, so one carries on when the other fails.

The focused boxes carry the load-balancer listeners and distributed egress on each host's own DPU, and the NAT gateway with an address on the GW DPUs.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    hosts["Tenant hosts<br/>bastion-1, db-1, web-1 to web-3"]
    dpu["Each host's own DPU<br/>load-balancer listeners, distributed egress<br/>(this document), public IPs"]
    gw["GW DPUs<br/>NAT gateway with an address<br/>(this document)"]
    leaf["Leaf internet VRF<br/>same configuration on every tray port"]
    border["Border"]
    inet(("Internet"))
    hosts --> dpu
    dpu -->|"internet link, eBGP"| leaf
    dpu <-->|"EVPN"| gw
    leaf --> border
    gw -->|"internet slot"| border
    border --> inet
    classDef focus stroke-width:3px
    class dpu,gw focus
```

### 2.2 Why Host BGP Anycast Is Not Enough

Host BGP anycast spreads traffic across every host that announces a VIP to its DPU. It does not cover two cases:

- **Backends with private addresses.** Every backend holds the VIP on its own interface and runs a BGP speaker. With no translation, a backend cannot serve the internet and keep only a private address.
- **Health from outside the host.** The tenant's own speaker decides when a backend serves. A backend whose application has failed while its speaker still runs keeps attracting traffic until the tenant's software notices.

The load balancer keeps the distributed shape of anycast and moves each piece onto the DPU. The DPU translates, so the backend keeps a private address and needs no BGP speaker. The DPU checks the backend from outside the host and withdraws the VIP itself. The VIP belongs to one VPC, is announced only by the DPUs of that load balancer's backends, and is never advertised into EVPN.

### 2.3 A Load Balancer on Its Backends' DPUs

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    client(("Client<br/>198.51.100.7")) --> border["Border"]
    border --> leaf["Leaf internet VRF<br/>203.0.113.40/32<br/>2 paths, ECMP"]
    subgraph w1["web-1"]
        d1["DPU: rules,<br/>check passing,<br/>VIP announced"]
        h1["10.20.1.11"]
    end
    subgraph w2["web-2"]
        d2["DPU: rules,<br/>check passing,<br/>VIP announced"]
        h2["10.20.1.12"]
    end
    subgraph w3["web-3"]
        d3["DPU: rules,<br/>check failing,<br/>VIP withdrawn"]
        h3["10.20.1.13, down"]
    end
    leaf --> d1 --> h1
    leaf --> d2 --> h2
    leaf -.-x d3
    d3 --> h3
```

The load balancer with VIP `203.0.113.40` has web-1, web-2 and web-3 as backends. Each DPU installs the translation for its own backend, checks it, and announces the VIP /32 only while the check passes. The leaf has one route per announcing DPU and spreads flows across them. When web-3's check fails, its DPU withdraws the route and the leaf stops sending it new flows. No component outside the three DPUs and the leaf takes part.

### 2.4 Who Owns What

```mermaid
flowchart TB
    caller["Caller<br/>picks the VIP, listeners,<br/>backends, health check"]
    subgraph core["Core"]
        lb["LoadBalancer<br/>validated, defaults resolved"]
        ctl["Controller<br/>state from DPU reports"]
    end
    subgraph dpus["Each backend's DPU, from the network config"]
        rules["Listener and reply rules"]
        check["Health check"]
        ann["VIP announcement"]
    end
    caller -->|"create, update, delete"| lb
    lb -->|"network config"| rules
    rules ~~~ check
    check -->|"passing"| ann
    ann -->|"report"| ctl
```

Core owns the object and resolves every default, so what it stores is what the DPUs render. Each backend's DPU owns the translation, the check and the announcement for its backend. Choosing backends, scaling them and naming the service belong to the caller.

### 2.5 Worked Example

Tenant `acme` has the VPC `prod`, with prefix `10.20.0.0/16` and VNI 2024501. The site places public IPs on the trays and has one GW group, `a`, whose two GW DPUs, `gw-a` and `gw-b`, list internet slots. Sections 3.1, 3.2 and 3.11.3 show the requests and the rendered configuration in full.

**A load balancer.** `web-1`, `web-2` and `web-3` serve HTTPS at `10.20.1.11`, `10.20.1.12` and `10.20.1.13`. `acme` creates the load balancer `web` with the VIP `203.0.113.40`, a listener TCP 443 to 8443, an HTTP check of `/healthz` on port 8080, and the three instances as backends. Section 3.1 adds a second listener for port 80.

Core checks that `acme` owns `prod`, that the VIP is free and outside `egress_pool` and `link_pool`, and that each backend has an interface in `prod` and no public IP. It fills the check's defaults, stores `web` as `pending`, and gives each backend's DPU an internet link for `prod` if it has none: one VLAN from `[tray_internet] vlans` and one /31 from `link_pool`. The caller chose the VIP, so Core allocates no public address.

Each backend's DPU finds one `LoadBalancerRender` on its `TrayInternetLink`. `vip`, `listeners` and `health_check` are the same on all three and `backend_address` differs. The listener becomes rule 30000 in each of the link's two NAT ACLs (section 3.2):

| DPU | `backend_address` | Inbound rule | Reply rule |
|---|---|---|---|
| web-1's | `10.20.1.11` | `203.0.113.40:443` to `10.20.1.11:8443` | `10.20.1.11:8443` to `203.0.113.40:443` |
| web-2's | `10.20.1.12` | `203.0.113.40:443` to `10.20.1.12:8443` | `10.20.1.12:8443` to `203.0.113.40:443` |
| web-3's | `10.20.1.13` | `203.0.113.40:443` to `10.20.1.13:8443` | `10.20.1.13:8443` to `203.0.113.40:443` |

Each DPU sends `GET /healthz` to port 8080 of its backend every 5 seconds. After three passes in a row it adds the VIP's blackhole route in `prod`'s VRF and announces `203.0.113.40/32` to the leaf's internet VRF on its link, and never into EVPN. The leaf holds one path per announcing DPU, and `web` reads `ready` once one DPU reports the rules staged and the VIP announced.

A client at `198.51.100.7:50123` connects to `203.0.113.40:443`. The border hands the SYN to the leaf, the leaf's ECMP picks web-2's link, and web-2's DPU rewrites the destination to `10.20.1.12:8443`. web-2 answers from `10.20.1.12:8443`, and its DPU rewrites the source to `203.0.113.40:443` and sends the reply out the same link. When web-3 then fails two checks in a row, its DPU withdraws the /32, the leaf keeps two paths, and `web` stays `ready` with web-3 unhealthy.

**A NAT gateway with an address.** `batch-1`, at `10.20.2.7`, has to reach a partner from one address. `acme` creates the NAT gateway `acme-egress` in `prod` with the address `203.0.113.50` and the source prefix `10.20.2.0/24`, which holds no backend of `web` (section 3.9). `prod` holds no internet slot yet, so Core places it on group `a` and assigns it an internet slot on VLAN 3001 of `gw-a` and of `gw-b`. The hash of the ids makes `gw-a` preferred (section 3.11.1).

Each GW DPU gets a `GwVpc` for `prod` with `nat_anchor` and one `NatGatewayRender`, whose `source_prefixes` is `10.20.2.0/24` and `translate_address` is `203.0.113.50`. With the default `gw_standby_prepend` of 5, `standby_prepend` is 0 on `gw-a` and 5 on `gw-b`.

Each tray DPU of `prod` gets `203.0.113.50` in `vpc_gw_addresses` and `192.0.0.8` in `vpc_nat_anchor`. The tray DPUs export only the anchor into EVPN, both GW DPUs announce `203.0.113.50/32` to the border, and both export the border's default to the tray DPUs, with `gw-b`'s routes prepended each way.

batch-1 connects from `10.20.2.7:40000` to `198.51.100.7:443`. Its DPU follows the shorter default over EVPN to `gw-a`, which rewrites the source to `203.0.113.50` with a port from 1024 to 65535 and sends the packet to the border on its slot. The border sends the reply to `gw-a` over the shorter path, and `gw-a` matches it to the connection, rewrites the destination to `10.20.2.7:40000` and sends it over EVPN to batch-1's DPU.

## 3. Detailed Design

### Part A: Load Balancing

### 3.1 The LoadBalancer Object

The load balancer `web` of section 2.5, as a `LoadBalancerCreationRequest` (ids shown as plain strings):

```json
{
  "tenant_organization_id": "acme",
  "vpc_id": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
  "address": "203.0.113.40/32",
  "listeners": [
    { "protocol": "LOAD_BALANCER_PROTOCOL_TCP", "port": 443, "target_port": 8443 },
    { "protocol": "LOAD_BALANCER_PROTOCOL_TCP", "port": 80,  "target_port": 8080 }
  ],
  "backend_instance_ids": [
    "5d3e9a17-2b6c-4f80-9e14-8c7a0b2f6d51",
    "8a2c6e10-7b4d-4f9e-b1a5-3c0d9e7f2b64",
    "c51b3f97-2e8a-4d6c-9f04-7a1e5b8d3c29"
  ],
  "health_check": {
    "type": "LOAD_BALANCER_HEALTH_CHECK_TYPE_HTTP",
    "port": 8080,
    "http_path": "/healthz"
  },
  "metadata": { "name": "web" }
}
```

`tenant_organization_id` names the caller's organization. Core refuses the create with `INVALID_ARGUMENT` unless that organization owns the VPC.

The caller supplies the VIP in `address`. It is a single IPv4 host address (/32) and must differ from every public IP, every NAT gateway address and every other load balancer's VIP, and lie outside `egress_pool` and `link_pool`. An address that another VPC released a short while ago is refused until its hold ends (section 3.6).

A load balancer takes 1 to 8 listeners. Each has a protocol, TCP or UDP, a `port` from 1 to 65535, and a `target_port`. A `target_port` of 0 on create means the same as `port`, and it is always set on read. Within one load balancer a protocol and port appears once, and a protocol and target port appears once.

`backend_instance_ids` holds at most 64 instances, none twice. Each must exist, belong to the caller's organization and have an interface in the VPC. The backend's address is the instance's IPv4 address in the VPC, so the object carries no private address. A load balancer may be created with no backends and filled later.

The health check is one per load balancer and every backend's DPU runs it. Zero values on create take the defaults: type TCP, `port` from the first TCP listener's `target_port`, a 5 second interval, a 5 second timeout, healthy after 3 passes in a row, unhealthy after 2 failures in a row. The check is a TCP connect or an HTTP request, so a load balancer with only UDP listeners must name the TCP port its backends answer on. The interval is 1 to 300 seconds, the timeout is 1 second up to the interval, and each threshold is 1 to 10. An HTTP check needs an `http_path` that starts with `/`. A TCP check takes no path.

`UpdateLoadBalancer` replaces the listeners, the backends and the health check in one call. The VIP and the VPC never change. The update names the caller's organization too, and Core refuses it unless that organization owns the load balancer's VPC, then checks the new backends as on create. `if_version_match` refuses the update if the load balancer changed since that version was read. Deleting an instance removes it from the backends of every load balancer that has it.

### 3.2 Translation on Each Backend's DPU

A backend's DPU renders the load balancer on its internet link for the VPC. Create and update allocate the link of every backend, and a backend has a link even when the instance has no public IP. Each listener becomes two rules on that link. On web-2's DPU:

| Direction | Match | Rewrite to |
|---|---|---|
| In | destination 203.0.113.40, TCP 443 | 10.20.1.12, port 8443 |
| In | destination 203.0.113.40, TCP 80 | 10.20.1.12, port 8080 |
| Out | source 10.20.1.12, TCP source port 8443 | 203.0.113.40, port 443 |
| Out | source 10.20.1.12, TCP source port 8080 | 203.0.113.40, port 80 |

The reply rules exist because HBN does not undo a destination translation from connection state: a reply from 8443 would otherwise leave untranslated. Both directions are stateless. A reply rule matches the backend's address, protocol and port and nothing else, so a reply can map back to only one VIP and port. That is why a backend port answers for one listener inside a load balancer and for one load balancer on an instance (section 3.7). The backend's outbound connections from other ports do not match a reply rule.

Rendered through NVUE, in the link's two NAT ACLs:

```yaml
acl:
  pubip_dnat_2024501:
    type: ipv4
    rule:
      '30000':
        action:
          dest-nat:
            translate-ip:
              10.20.1.12: {}
            translate-port:
              '8443': {}
        match:
          ip:
            dest-ip: 203.0.113.40/32
            dest-port:
              '443': {}
            protocol: tcp
  pubip_snat_2024501:
    type: ipv4
    rule:
      '30000':
        action:
          source-nat:
            translate-ip:
              203.0.113.40: {}
            translate-port:
              '443': {}
        match:
          ip:
            protocol: tcp
            source-ip: 10.20.1.12/32
            source-port:
              '8443': {}
```

The rule indices order the link's translations. Public IP rules start at 1, load balancer rules take 30000 to 59999, and the NAT gateway's port translation starts at 60000. A load balancer owns 16 indices by its position in the link's id-ordered list.

A connection end to end:

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant C as Client<br/>198.51.100.7
    participant L as Leaf
    participant D as web-2's DPU
    participant B as web-2<br/>10.20.1.12
    C->>L: SYN to<br/>203.0.113.40:443
    L->>D: ECMP picks<br/>web-2's link
    D->>D: rewrite to<br/>10.20.1.12:8443
    D->>B: SYN to<br/>10.20.1.12:8443
    B->>D: SYN-ACK from<br/>10.20.1.12:8443
    D->>D: rewrite source<br/>to 203.0.113.40:443
    D->>L: SYN-ACK from<br/>203.0.113.40:443
    L->>C: SYN-ACK
```

Every packet of a flow goes through the same DPU in both directions. A flow needs no state from any other DPU.

A UDP listener renders the same two rules with `protocol: udp`.

### 3.3 Health Checks and Announcement

The agent runs each check from the DPU. The backend is reachable only inside the VPC's VRF in HBN's network namespace, so the checks run on a thread of their own that enters that namespace and binds each socket to the VRF device. The probe leaves from the instance's gateway address on that DPU, so the backend has to accept connections from it.

A TCP check passes when the connect succeeds. An HTTP check sends `GET http_path` and passes on any 2xx or 3xx status.

```mermaid
flowchart TB
    start(["Check starts"]) --> unhealthy
    unhealthy["Unhealthy<br/>VIP not announced"]
    healthy["Healthy<br/>VIP announced"]
    unhealthy -->|"healthy_threshold<br/>passes in a row"| healthy
    healthy -->|"unhealthy_threshold<br/>failures in a row"| unhealthy
```

A new check starts unhealthy and is due at once. A check whose settings changed starts over the same way. When the agent restarts without a reboot of the DPU, a backend it announced before the restart stays announced until its check fails `unhealthy_threshold` times in a row.

The VIP /32 is always in the prefix list the leaf may hear on the link. It originates as a blackhole static route in the VPC's VRF only while the backend is healthy. The agent adds the route when the backend becomes healthy and removes it when the backend becomes unhealthy, and BGP withdraws it from the leaf. Removing the route reaches the leaf faster than editing the prefix list. The VIP is never advertised into EVPN.

With the defaults, a backend that stops answering is withdrawn after two failed checks, one NVUE apply and one BGP update. A recovered backend is announced again after three passes.

A server that loses power needs no check: its DPU's session to the leaf drops and the leaf removes its routes. A host OS that hangs while its DPU keeps running is caught by the check.

The DPU reports each load balancer it renders with a state, a message and whether its backend is healthy. It reports `ready` once the rules are staged and the VIP is announced. Core shows the result per backend in `status.backends` as `health`: unknown, healthy or unhealthy.

### 3.4 The Leaf and Flow Stability

Which backend gets a flow is decided by the leaf's ECMP hash over the paths to the VIP. When a backend leaves the set, plain ECMP rehashes and can move flows of healthy backends too. Resilient hashing on the leaf keeps the flows of the remaining backends where they were and moves only the flows of the backend that left. When a backend joins or recovers, some flows of the others move to it and reset, with either kind of hashing.

UDP has no connection to reset. When ECMP moves a UDP flow, its datagrams reach another backend with no signal to either end. A service that keeps per-client state over UDP has to tolerate that or carry its own session identifier.

With backends behind several leaves, the border picks a leaf first, so each leaf gets an equal share of flows whatever its number of backends. An even spread needs backends placed evenly across leaves or a border that weights paths.

The leaf's hashing mode is a site prerequisite set at leaf commissioning (section 1.3.1). NICo does not configure it.

### 3.5 Driving a Load Balancer from a Controller

A controller that follows a changing backend set, for example a Kubernetes service controller on a cluster of instances, needs four calls:

1. `CreateLoadBalancer` with the VIP, the service's ports as listeners, the node port as `target_port`, a health check against it, and the instances that have a ready endpoint.
2. As endpoints move, `UpdateLoadBalancer` with the new `backend_instance_ids` and `if_version_match` set to the version it read. A backend taken out frees its internet link unless a public IP, an egress address or another load balancer still needs it.
3. `FindLoadBalancersByIds` to read `status.state`, `status.message` and each backend's `health`, and to publish the VIP once the state is `ready`.
4. `DeleteLoadBalancer` when the service goes away.

`FindLoadBalancerIds` filters by `vpc_id`, `backend_instance_id` and `state`.

An update that changes the listeners or the health check changes what every backend's DPU renders. The earlier reports stop counting, so the load balancer reads `pending` until a backend's DPU reports the new configuration staged and announced. A changed health check starts over unhealthy on every backend (section 3.3). An update that changes only the backends keeps the reports of the backends that stay.

### 3.6 Lifecycle

One controller pattern serves six object kinds: public IP, NAT gateway, load balancer, interconnect attachment, endpoint service and endpoint. A load balancer and a NAT gateway are each `pending`, `ready`, `error` or `deleting`, and every status carries the state and a message with the reason.

Each DPU's agent fetches its network config from Core with `GetManagedHostNetworkConfig`, and the config carries the DPU's GW configuration with a version. The agent reports with `RecordDpuNetworkStatus` the version it applied and a status per object it renders. A NAT gateway is `ready` when every DPU that renders it reported it applied. A load balancer is `ready` when at least one backend's DPU reported the rules staged and the VIP announced, which needs a healthy backend.

The load balancer `web` from create to delete, as one backend's DPU sees it:

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant C as Caller
    participant K as Core
    participant D as web-2's DPU
    participant L as Leaf
    C->>K: CreateLoadBalancer
    K->>K: validate, store,<br/>pending
    D->>K: fetch network config
    K-->>D: load_balancers,<br/>new version
    D->>D: stage rules,<br/>run health check
    D->>L: announce VIP /32<br/>once healthy
    D->>K: applied version,<br/>ready, healthy
    K->>K: ready
    C->>K: DeleteLoadBalancer
    K->>K: deleting
    D->>K: fetch network config
    K-->>D: new version<br/>without web
    D->>L: withdraw VIP /32
    D->>K: applied version,<br/>web dropped
    K->>K: remove the row
```

What a caller reads for the load balancer `web`:

- Just created: `pending`, "DPU fm100ds... has not reported it yet".
- No backends: `pending`, "it has no backend". This case is never late.
- Rules staged and no backend healthy: `pending`, "DPU fm100ds...: health check failing: connection refused".
- One backend healthy: `ready`, with no message. `status.backends` shows which backends are healthy.
- HBN refused the rules on a backend's DPU: `error`, "DPU fm100ds...:" followed by HBN's error.
- `pending` for more than 5 minutes: still `pending`, and the message ends with "for longer than expected". `deleting` for more than 10 minutes reads the same way.

A read of the `ready` load balancer returns:

```json
{
  "config": { "address": "203.0.113.40/32" },
  "status": {
    "state": "LOAD_BALANCER_STATE_READY",
    "backends": [
      { "instance_id": "5d3e9a17-2b6c-4f80-9e14-8c7a0b2f6d51",
        "health": "LOAD_BALANCER_BACKEND_HEALTH_HEALTHY", "message": "VIP announced" },
      { "instance_id": "8a2c6e10-7b4d-4f9e-b1a5-3c0d9e7f2b64",
        "health": "LOAD_BALANCER_BACKEND_HEALTH_HEALTHY", "message": "VIP announced" },
      { "instance_id": "c51b3f97-2e8a-4d6c-9f04-7a1e5b8d3c29",
        "health": "LOAD_BALANCER_BACKEND_HEALTH_UNHEALTHY",
        "message": "health check failing: HTTP 503" }
    ]
  },
  "version": "V2-T1766224800000000"
}
```

A DPU whose last report is older than `gw_report_stale_after` (default 3 minutes) does not change an object's state. A load balancer stays `ready` while another backend's DPU still reports it `ready`. When every DPU that reported it `ready` went quiet, it keeps its state and the message reads "not confirmed since 2026-12-20T10:15:00Z: DPU fm100ds... stopped reporting". The health of a backend on a quiet DPU reads unknown, with the message "its DPU stopped reporting; healthy at 2026-12-20T10:15:00Z".

Delete marks the object and takes it off the DPUs. It reads `deleting` with a message such as "waiting for DPU fm100ds... to drop 203.0.113.40" until every DPU dropped it. Then the row is removed. A DPU that left the site is still waited for, until it reports or the operator records it fenced with `dpu fenced` (section 3.7 of [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)). Deleting an object twice changes nothing.

A released VIP or gateway address is held from other VPCs until every DPU dropped it and `public_address_reuse_delay` (default 5 minutes) has passed since the release. A create in another VPC during the hold is refused with "address 203.0.113.40 was released a short while ago and cannot be taken yet". The same VPC can take the address again at once by naming it. The new object stays off the DPUs until every DPU dropped the old one, as section 3.10 of [#10321](https://github.com/dsx-ai-factory/infra-controller/pull/10321) describes for public IPs.

A VPC cannot be deleted while a load balancer or NAT gateway of it exists or is still being removed from its DPUs.

### 3.7 Constraints

- **No public IP on a backend.** HBN gives every one-to-one translation the same priority, so a public IP's translation would take the load balancer's replies. Core refuses a backend that is the target of a public IP in the same VPC, and refuses a public IP whose target is a backend of a load balancer in that VPC.
- **A backend port answers for one listener.** Two listeners of one load balancer cannot share a protocol and `target_port`. A listener whose protocol and `target_port` another load balancer already sends to on one of the same backends is refused with "give the listener another target port". The reply rule matches on the backend's port alone (section 3.2).
- **One VPC.** Every backend has an interface in the load balancer's VPC and belongs to the organization that owns the VPC.
- **Internet links.** Each backend needs an internet link for the VPC, which takes one VLAN from `[tray_internet] vlans` on its DPU and one /31 from `link_pool`. A create or update that finds neither free is refused.
- **Tray placement.** Without `public_ip_placement = "tray"` and a `[tray_internet]` section, create and update are refused.
- **Routing profile.** A load balancer or NAT gateway in a VPC whose routing profile is not in `internet_routing_profiles`, or that overrides its route-target imports, is refused. Section 3.5 of the public IP design gives the reason.
- **Limits.** 8 listeners and 64 backends per load balancer.

### 3.8 Failure Behavior

| Event | Effect |
|---|---|
| Backend application stops answering | After `unhealthy_threshold` failed checks and one NVUE apply, the DPU withdraws the VIP. New flows go to the other backends. |
| Backend host or DPU powered off | Its session to the leaf drops and the leaf removes its routes, with no health check involved. |
| Backend recovers | Announced again after `healthy_threshold` passes. With resilient hashing, only the flows hashed to its returning buckets move. |
| Every backend unhealthy | The VIP is withdrawn everywhere and the load balancer reads `pending` (open question 3). |
| Agent restarts on a backend's DPU | A backend announced before the restart stays announced until its check fails. |
| Agent stops on a backend's DPU | The DPU stops reporting. After `gw_report_stale_after` the backend's health reads unknown (open question 4). |
| Backend instance deleted | It is removed from the load balancer's backends. |
| HBN refuses the rules on one DPU | That DPU reports an error and the load balancer reads `error` with HBN's message. |

### Part B: NAT Gateway

### 3.9 When to Use It

A `NatGateway` gives a VPC's instances outbound port translation. It has two placements, chosen by whether the request carries an `address`. A gateway with an address has exactly one.

With an `address`, the VPC leaves with one stable address, for example because a partner allow-lists it:

```json
{
  "tenant_organization_id": "acme",
  "vpc_id": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
  "address": "203.0.113.50/32",
  "metadata": { "name": "acme-egress" }
}
```

Like a load balancer create, the request is refused unless the organization in `tenant_organization_id` owns the VPC.

The address is a single IPv4 host address and must differ from every public IP, every other gateway address and every load balancer VIP, and lie outside `egress_pool` and `link_pool`. The site needs at least one GW DPU. The gateway address reaches the border over the slot's BGP session. Create assigns the VPC an internet slot on every GW DPU of its internet group. A VPC that holds no internet slot yet is placed on an internet group first, and the create is refused with `RESOURCE_EXHAUSTED` when every internet group is at `gw_max_vpcs_per_dpu`, or when the gateway's rules would take a GW DPU of the VPC's group over `gw_max_nat_rules_per_dpu` (section 3.10).

Without an `address`, egress is distributed: each tray DPU translates its own instance to an egress address the site picks for that DPU and VPC from `[tray_internet] egress_pool`. This needs `public_ip_placement = "tray"` and an `egress_pool`. Without them a request with no address is refused.

`source_prefixes` limits either kind to the listed IPv4 prefixes, each inside a private prefix of the VPC. Instances outside them get no egress from the gateway. Left empty, the gateway translates every private prefix of the VPC.

A VPC can have several gateways, for example one per subnet, so that each subnet leaves with an address of its own. The source prefixes of two gateways of a VPC never overlap, so an instance address belongs to at most one gateway. A gateway with no source prefixes covers the whole VPC and is the VPC's only gateway. Core refuses a create whose prefixes overlap those of another gateway of the VPC, a create without source prefixes in a VPC that has a gateway, and any create in a VPC whose gateway has none. Gateways with an address share the VPC's one internet slot on each GW DPU of the group.

A tray DPU holds one default route for each VPC of its instance: the leaf's, from its internet link, when it has a link, and the GW DPUs' otherwise. The leaf's wins at local preference 200. One VPC can therefore have gateways of both kinds on separate source prefixes. An instance under a gateway without an address leaves through its own link, and an instance under a gateway with an address through the GW DPUs. The target of a public IP in tray placement has a link too and leaves with its public IP. A backend of a load balancer always has a link, and its DPU cannot send the backend's replies to the leaf and the backend's own connections to the GW DPUs, because both leave from the same address toward the same destinations. Core therefore refuses, with `FAILED_PRECONDITION`, a gateway with an address whose source prefixes hold a backend of a load balancer of the VPC, and a backend inside the source prefixes of such a gateway. An instance with addresses under gateways of both kinds has one DPU, which gets the leaf's default. The network config check finds it, the gateway with an address reads `error`, "DPU fm100ds...: its instance has addresses under gateways with and without an address", and the VPC's other DPUs are unaffected.

HBN keeps port translation state in one connection-tracking zone for the whole DPU. Core therefore never sends a DPU port translation for a VPC that overlaps another VPC translated on it. A gateway with an address is refused when the VPC's address space overlaps another VPC that has one. A VPC that shares address space with any other VPC gets no GW slot, so it cannot have a gateway with an address. A gateway without an address is refused when the VPC overlaps another VPC of one of its instances. A new VPC prefix that would create such an overlap is refused too. The network config repeats the check for every DPU. When it fails, the DPU gets no port translation for that VPC and the gateway reads `error`, "DPU fm100ds...: port translation is off on this DPU: the VPC's address space overlaps another VPC that is translated on the same DPU". The message never names the other VPC.

The RPCs are `CreateNatGateway`, `FindNatGatewayIds`, `FindNatGatewaysByIds` and `DeleteNatGateway`. A gateway is replaced by deleting it and creating a new one.

### 3.10 Where It Is Rendered

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 240}}}%%
flowchart TB
    subgraph a["With an address"]
        h1["batch-1 10.20.2.7"]
        t1["batch-1's DPU"]
        e1["GW DPU: VPC routing instance<br/>port translation<br/>to 203.0.113.50"]
        b1["Border"]
        h1 --> t1
        t1 -->|"slot routes<br/>over EVPN"| e1
        e1 -->|"internet slot"| b1
    end
    subgraph b["Without an address"]
        h2["db-1 10.20.1.20"]
        t2["db-1's DPU<br/>port translation<br/>to 203.0.113.129"]
        l2["Leaf internet VRF"]
        h2 --> t2
        t2 -->|"internet link,<br/>announces 203.0.113.129/32"| l2
    end
    b1 ~~~ h2
```

**With an address.** A NAT gateway with an address renders on the VPC's internet group. A group serves internet traffic when its GW DPUs list internet slots (`vpc-public-ip.md` section 1.2), and groups that serve one function are recommended: NAT churn and a refused revision stall changes for every VPC on a GW DPU, interconnects included.

Every GW DPU of the internet group renders the gateway, with the same address and the same translation rules. One of them is the VPC's preferred GW DPU and carries its traffic. The others are standby (section 3.11). GW DPUs of other groups do not render it. A GW DPU carries the VPC as the VPC's own routing instance, with the same L3 VNI. It imports the VPC's own route target and its GW route target, and exports under the GW route target, which a peered VPC never imports (section 3.3 of the interconnect design, [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)). The VPC's internet slot is an uplink sub-interface in that instance toward the border. The GW DPU peers with the border on the slot and accepts exactly its `internet_routes`, for example `0.0.0.0/0`, from it. It exports what it learned into the VPC's EVPN routes, so the VPC's tray DPUs send outside traffic to a GW DPU. A GW DPU holds no static route for `internet_routes` on such a slot, and one whose border session is down has nothing to export. On the slot, the GW DPU translates each gateway's source prefixes to that gateway's address with ports 1024 to 65535, one rule per source prefix and protocol for TCP, UDP and ICMP. A gateway without source prefixes gets one set of rules per private prefix of the VPC. The rules of all the VPC's gateways are numbered from 60000, and their order does not matter because their sources never overlap. Once site prefixes can be routable ([#9307](https://github.com/dsx-ai-factory/infra-controller/pull/9307)), prefixes of the VPC carved from one leave untranslated. The GW DPU announces the gateway address to the border while it learns the NAT anchor from the VPC's tray DPUs (section 3.11.2). The gateway address is never the slot's own address.

The gateway is `ready` when every GW DPU of the VPC's group reported the rules staged. Each GW DPU also reports, in `announced`, whether the gateway addresses are among the routes it sends the border on the slot session, and the gateway's status lists the GW DPUs that do. The state follows the configuration and the list follows the network: a gateway whose border sessions are all down stays `ready` with an empty list, and it never moves between states as sessions come and go. A deleted gateway is waited for on those DPUs only. A change to a VPC in one group does not change the GW config or its version on a GW DPU of another group.

**Without an address.** A tray DPU gets an egress address for a VPC when its instance has an interface in the VPC and the instance's address is inside the gateway's prefixes. The DPU gets an internet link for the VPC if it has none, translates its instance's /32 to the egress address with the same port range and protocols, and announces the egress address /32 to the leaf on the link. Replies come back to the DPU that holds the connection. The port translation rules are numbered after the one-to-one rules, so an instance with a public IP keeps leaving with it. Instances and gateways can come and go in any order: each DPU's egress addresses follow the VPCs of its instance.

The gateway is `ready` when every tray DPU that holds an egress address for the VPC reported the rules staged. While no instance of the VPC needs it, it reads `pending`, "no instance of the VPC needs it yet", and is never late. A DPU that needs an egress address and finds no free link VLAN or pool address puts the gateway in `error`, "no internet link or egress address left for DPU fm100ds...", until a later request succeeds.

Deleting a gateway without an address reads `deleting`, "waiting for DPU fm100ds... to drop its egress address", until the tray DPUs dropped theirs.

A site configures the two placements like this:

```toml
public_ip_placement = "tray"
gw_max_vpcs_per_dpu = 20
gw_max_nat_rules_per_dpu = 360
gw_l3vni_vlans = { start = 1000, end = 1999 }
gw_standby_prepend = 5   # default

[tray_internet]
vlans = [2994, 2995, 2996, 2997]
link_pool = "100.127.0.0/24"
peer_asn = 65100
egress_pool = "203.0.113.128/25"

[[gw_dpus]]
dpu_machine_id = "fm100ds..."
group = "a"
internet_routes = ["0.0.0.0/0"]
border_asn = 65001

[[gw_dpus.internet_slots]]
uplink = "p0_if"
vlan_id = 3001
address = "198.51.100.1/31"
gateway = "198.51.100.0"
```

**GW groups.** Each `[[gw_dpus]]` entry has an optional `group`, a name of 1 to 32 letters, digits, `-` or `_`, and `default` when absent. GW DPUs with the same group back each other up, and a group is typically two GW DPUs. A VPC holds at most one group per function, and Core refuses to start when one group's GW DPUs list different slot kinds. All of a VPC's internet slots are on its internet group's GW DPUs, and only they render its NAT gateways with an address. Core chooses the internet group when the VPC takes its first internet slot. When the VPC's interconnect group also serves internet traffic and has room, Core keeps the VPC there. Otherwise it takes the group with the fewest VPCs among those where every GW DPU carries fewer than `gw_max_vpcs_per_dpu` VPCs, has room for the VPC's NAT rules under `gw_max_nat_rules_per_dpu`, and has a free internet slot, the first by name among equals. The VPC stays on that group until its last internet slot is released. Each slot assignment records the group it was taken in, and the VPC's internet group is the one on its internet slot assignments.

`gw_max_vpcs_per_dpu` is a site setting from 1 to 1000 that bounds the routing instances one GW DPU carries. The default of 20 matches the number of routing instances the DPU software is validated for, and a site whose DPU software is validated for more raises it. When every internet group has a GW DPU at that number, a create that needs a VPC's first internet slot is refused with `RESOURCE_EXHAUSTED`, and the message says a GW group must be added. When a group has room but one of its GW DPUs has no free slot, the create is refused with `FAILED_PRECONDITION`, "GW DPU fm100ds... has no free internet slot".

`gw_max_nat_rules_per_dpu` bounds the NAT rules one GW DPU carries, as section 3.1 of `vpc-public-ip.md` defines. A NAT gateway with an address counts three rules for each of its source prefixes, one per protocol, on every GW DPU of its group, and a gateway without source prefixes counts each private prefix of the VPC. A create that would take a GW DPU of the VPC's group over the setting is refused with `RESOURCE_EXHAUSTED`, and the message names the GW DPU. The VPC stays on its group.

`gw_l3vni_vlans` is the range from which Core fixes the L3 VNI VLAN of each VPC on a GW DPU, as section 3.1 of the interconnect design ([#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)) describes.

A site grows by adding a group: two more GW DPUs with their slots. Existing VPCs do not move. With internet groups `a` and `b` of two GW DPUs each and `gw_max_vpcs_per_dpu = 20`, the first VPC that needs an internet slot goes to `a`, the second to `b`, and so on. The site carries 40 such VPCs, and the create for the 41st is refused until the operator adds group `c`. A site that sets no `group` has one group, `default`, and every GW DPU carries every VPC that uses GW DPUs, up to that number.

GW DPUs join and leave groups as section 3.1.1 of the interconnect design ([#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)) describes. A DPU added to a group takes slots for the group's VPCs when Core starts. A DPU that leaves keeps its slots until it reports or is fenced. Core refuses to start when a DPU that holds slots is configured under another group.

### 3.11 Preferred and Standby GW DPUs

Port translation keeps the state of a connection on the GW DPU that translated its first packet, and the GW DPUs of a group share no connection state. Both directions of a connection therefore have to cross the same GW DPU. Every GW DPU of the VPC's internet group renders the VPC's gateways, with the same addresses and the same rules, and routing sends the VPC's traffic through one of them at a time.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 220}}}%%
flowchart TB
    tray["Tray DPUs of VPC prod<br/>originate the anchor 192.0.0.8/32,<br/>drop the gateway /32s locally"]
    ea["gw-a, preferred<br/>translates prod"]
    eb["gw-b, standby<br/>same rules, no traffic"]
    border["Border"]
    tray <-->|"EVPN: anchor up,<br/>default down"| ea
    tray <-.->|"EVPN: anchor up,<br/>default down, prepended"| eb
    ea <-->|"slot: /32s up,<br/>default down"| border
    eb <-.->|"slot: /32s up, prepended,<br/>default down"| border
```

The solid lines are the paths in use. The dotted lines are announced with a longer AS path and are used when the solid ones are gone.

#### 3.11.1 Order and Standby Prepend

Core orders the GW DPUs of the group for each VPC that holds an internet slot. For every GW DPU of the group it hashes the VPC id together with the DPU's machine id, and it sorts the DPUs by the result. This is rendezvous hashing. The first DPU in the order is the VPC's preferred GW DPU, and the others are standby. The order depends on nothing but the ids, so Core computes the same one every time it builds a config, and it stores nothing for it. Across many VPCs each GW DPU of a group is preferred for about the same share of them. No operator setting names the preferred GW DPU, and all gateways of one VPC use the same one.

The k-th standby in the order prepends its own ASN `gw_standby_prepend + k - 1` times in two places:

- On the routes of the VPC's internet slot that it exports to the VPC's tray DPUs. In the usual case that is the default route.
- On the gateway addresses and the public IPs in GW placement it announces to the border for that VPC.

The preferred GW DPU prepends nothing. A tray DPU then holds one default per GW DPU, each of a different AS-path length, and installs the shortest one, through the preferred GW DPU. The border holds one path per GW DPU to each of those addresses and does the same. When the shortest path is withdrawn, traffic moves to the first standby, and no two GW DPUs ever tie. A tie would put both in one multipath group, with the problem described below. In a group of two this is `gw_standby_prepend` on the one standby.

`gw_standby_prepend` is a site setting from 1 to 10, with a default of 5. Core refuses to start with a value outside that range. One value applies to every group of the site.

The choice of one path depends on how BGP treats paths of different length. The DPU's NVUE setting `multipath: aspath-ignore: on` is `bestpath as-path multipath-relax`: paths through different neighbor ASNs form a multipath group only when their AS paths are equally long, so the prepended path stays out of the group. `bestpath as-path ignore` is a different setting and must stay off. With it the AS-path length is not compared at all, both GW DPUs would be used at once, and connections whose two directions crossed different GW DPUs would fail. The border has the same requirement (section 1.3.1).

The order applies to the internet slot only. Routes of an interconnect attachment are never prepended: both GW DPUs carry them, and they need no connection state. Public IPs in GW placement are stateless as well. Their VPC's outbound traffic follows the same default to the preferred GW DPU, the border sends their inbound traffic to the same one, and either GW DPU can translate either direction.

#### 3.11.2 The Gateway Address and the Default Route

Every GW DPU of the group announces the gateway addresses, and the VPC's public IPs in GW placement, to the border through a route that holds only while the VPC's tray DPUs are reachable. NICo reserves one address for this, the NAT anchor `192.0.0.8/32`, the IPv4 dummy address of RFC 7600. Core sends the anchor to every tray DPU that carries an FNN VPC at a site with GW DPUs, and with it the VPC's gateway addresses and its public IPs in GW placement. The tray DPU renders a blackhole route for the anchor in the VPC's VRF. When the VPC has either kind of address, the DPU exports the anchor into the VPC's EVPN routes under the VPC's own route target, and renders a blackhole route for each of those /32s that stays on the DPU. A VPC without one keeps the anchor to itself.

A GW DPU of the group imports the VPC's target and so learns the anchor from every tray DPU of the VPC. It renders each of those /32s as a static route with the anchor as its next hop and redistributes it to the border session only. The static route is active only while the anchor resolves, so a GW DPU that can no longer reach any tray DPU of the VPC withdraws them from the border by itself. It stops attracting replies it could not deliver. Next-hop resolution through the default route stays off in the VPC's VRF; with it on, the static route would resolve through the border's default and stay up with no tray DPU behind it. Any other route that covers the anchor does the same, so NICo refuses a VPC or network segment prefix, a tenant site prefix, an `internet_routes` entry other than the default, a slot address, a `site_fabric_prefixes` entry, a public address, or a public, link or egress pool that covers it. It refuses the public address `192.0.0.8` at every site, so a site that adds GW DPUs later holds none.

Every VPC uses the same anchor. Each VPC's VRF holds its own copy, and a GW DPU's VRF for a VPC imports only that VPC's own target and its GW route target, so the anchor of another VPC never resolves a GW DPU's static route. A GW DPU never sends one of these /32s into EVPN. A VRF has one route map on its export into EVPN, `EXPORT_RT_<vrf>_V4`, which also carries the route targets a routing profile sets per prefix. On a GW DPU that map denies them in rule 65534, after the route target rules and before the closing permit. A route target rule passes a route on to the next rule, so the deny holds for a route it matched. The GW DPU renders the map for every VPC it carries, also when the routing profile sets no route targets per prefix. The filter is on the VRF's export, so it holds whatever outbound policy the DPU's EVPN session carries.

The default route travels the other way. The GW DPU learns `internet_routes` from the border on the slot session and exports them to the tray DPUs. A GW DPU whose border side is down has no default to export, and the tray DPUs stop sending it traffic.

A reply to a translated connection is matched against the connection state on the slot, rewritten, and routed to the instance. It never follows the static route. What follows from the anchor:

- A packet from outside to the gateway address that matches no connection follows the static route to a tray DPU and is dropped there by its local /32.
- An instance that connects to a gateway address or a GW-placed public IP of its own VPC is dropped on its own tray DPU.
- A VPC peered with this one imports the VPC's own route target. It learns the anchor and no route for these addresses, so its replies to a connection that came from a gateway address leave through its own way out. Its own anchor blackhole wins over the learned one, so a packet one of its instances sends to the anchor is dropped on its own tray DPU. Without it, the remote tray DPU would send the packet back in the peered VPC's VNI and the two would pass it between them until its TTL ran out.
- The border sees a path of one AS for the address, the GW DPU's, with the standby's prepends.
- The GW DPU holds one multipath group for the anchor over the tray DPUs of the VPC, whatever the number of gateways.

#### 3.11.3 Example

VPC `prod` has two subnets. `10.20.1.0/24` holds the other hosts of the running example and leaves through a gateway without an address. `10.20.2.0/24` holds a batch host, `batch-1`, at `10.20.2.7`, whose traffic has to come from one address a partner can allow. The tenant creates:

```json
[
  { "vpc_id": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10", "address": "203.0.113.50/32",
    "source_prefixes": ["10.20.2.0/24"], "metadata": { "name": "acme-egress" } }
]
```

`prod`'s internet group is `a`, which has two GW DPUs:

- `gw-a`, AS 65201. Its internet slot for `prod` is VLAN 3001 with `198.51.100.1/31`, and the border is at `198.51.100.0`.
- `gw-b`, AS 65202. Its slot is VLAN 3001 with `198.51.100.3/31`, and the border is at `198.51.100.2`.

The border is AS 65001 and originates the default. batch-1's DPU is AS 65312. The ASNs between a tray DPU and a GW DPU depend on the site's fabric. In this example there are three: 65121 for the tray's leaf, 65110 for the spines and 65122 for the GW DPUs' leaf.

For `prod`, the hash puts `gw-a` first, so `gw-a` is preferred and `gw-b` is standby. With `gw_standby_prepend = 5`, `gw-b` shows its ASN six times where `gw-a` shows its own once:

| Route, and who holds it | Through `gw-a` | Through `gw-b` |
|---|---|---|
| `0.0.0.0/0` on batch-1's DPU | `65121 65110 65122 65201 65001` | `65121 65110 65122 65202 65202 65202 65202 65202 65202 65001` |
| `203.0.113.50/32` on the border | `65201` | `65202 65202 65202 65202 65202 65202` |

batch-1's DPU installs the default through `gw-a`, and the border sends replies for the gateway address to `gw-a`. db-1's DPU has an internet link for its gateway without an address, so the leaf's default wins there and db-1 never uses the GW DPUs.

A connection from batch-1 at `10.20.2.7` to `198.51.100.7:443` goes to `gw-a` over EVPN and leaves the slot as `203.0.113.50` with a translated port. The reply reaches the border, which sends it to `gw-a`, and `gw-a` reverses the translation.

`gw-b` renders the following, abridged to the gateways' parts. `gw-a` differs in the slot address, the neighbor and the two prepends.

```yaml
interface:
  p0_if.3001:
    type: sub
    base-interface: p0_if
    vlan: 3001
    ip:
      address:
        198.51.100.3/31: {}
      vrf: vpc_2024501
    acl:
      pubip_snat_2024501: { outbound: {} }
acl:
  pubip_snat_2024501:
    type: ipv4
    rule:
      '60000': # source 10.20.2.0/24, tcp: to 203.0.113.50, ports 1024-65535
      '60001': # the same for udp
      '60002': # the same for icmp
router:
  policy:
    prefix-list:
      GW_SLOT_ROUTE_PREFIX_LIST_2024501:    # permit 0.0.0.0/0 exactly
      GW_NAT_ADDRESS_PREFIX_LIST_2024501:   # permit 203.0.113.50/32
      GW_BORDER_PREFIX_LIST_2024501:        # the same /32
    route-map:
      gw_from_border_2024501:   # permit GW_SLOT_ROUTE_PREFIX_LIST_2024501, tag 65104, prepend 65202 five times
      gw_to_border_2024501:     # permit GW_BORDER_PREFIX_LIST_2024501, prepend 65202 five times
      gw_slot_static_2024501:   # permit GW_NAT_ADDRESS_PREFIX_LIST_2024501, deny the rest
      EXPORT_RT_vpc_2024501_V4:   # 65534 deny GW_NAT_ADDRESS_PREFIX_LIST_2024501, 65535 permit
      dpu_to_evpn:
        rule:
          # permit tag 65104: the slot routes, prepended on the way in
vrf:
  vpc_2024501:
    router:
      static:
        203.0.113.50/32:                 # via 192.0.0.8
      bgp:
        address-family:
          ipv4-unicast:
            redistribute:
              static:
                route-map: gw_slot_static_2024501
            route-export:
              to-evpn:
                route-map: EXPORT_RT_vpc_2024501_V4
        neighbor:
          198.51.100.2:
            type: numbered
            remote-as: 65001
            address-family:
              ipv4-unicast:
                enable: on
                policy:
                  inbound:
                    route-map: gw_from_border_2024501
                  outbound:
                    route-map: gw_to_border_2024501
```

Every tray DPU of `prod` renders the anchor, the gateway address and a static redistribution that lets only the anchor out:

```yaml
router:
  policy:
    prefix-list:
      TRAY_NAT_ANCHOR_PREFIX_LIST_2024501:   # permit 192.0.0.8/32 exactly
    route-map:
      tray_static_2024501:                   # permit TRAY_NAT_ANCHOR_PREFIX_LIST_2024501, deny the rest
vrf:
  vpc_2024501:
    router:
      static:
        192.0.0.8/32:                    # blackhole, exported into EVPN
        203.0.113.50/32:                 # blackhole, stays on this DPU
      bgp:
        address-family:
          ipv4-unicast:
            redistribute:
              static:
                route-map: tray_static_2024501
```

#### 3.11.4 Failure and Return

No connection state is shared between GW DPUs. When a VPC moves from one GW DPU to the other, the VPC's open connections through its gateways are reset: the new GW DPU has no state for them and drops their packets, and the two ends time out or retry. New connections work as soon as the tray DPUs and the border have both moved. The gateway addresses do not change.

| Event | Tray DPUs | Border | Open connections | New connections |
|---|---|---|---|---|
| The preferred GW DPU fails | Lose its default and install the standby's. | Loses the session and uses the standby's path. | Reset. | Through the standby. |
| The preferred GW DPU loses its fabric side | Lose its default and install the standby's. | The preferred GW DPU no longer learns the anchor and withdraws the gateway addresses. The border uses the standby's path. | Reset. | Through the standby. |
| The preferred GW DPU loses its border side | The preferred GW DPU loses the border's default and withdraws it. They install the standby's. | Loses the session and uses the standby's path. | Reset. | Through the standby. |
| The standby fails | Drop a path they did not use. | Drops a path it did not use. | Continue. | Through the preferred GW DPU. The VPC has no standby until it returns. |
| One tray DPU of the VPC leaves | The others change nothing. | Nothing changes. The anchor still resolves over the others. | Those of the other instances continue. | Unaffected for the other instances. |
| Every tray DPU of the VPC leaves | None is left. | Both GW DPUs lose the anchor and withdraw the gateway addresses, and the border has no route to them. | None exist. | None. The VPC has no instance. |
| The preferred GW DPU returns | Install its shorter default again. | Uses its shorter path again. | Those opened through the standby are reset. | Through the preferred GW DPU. |

Return is revertive. The order is fixed by the ids, so a preferred GW DPU that comes back announces the shorter paths again, and tray DPUs and border move back to it without any action by Core or the operator. It announces the default to the tray DPUs once its border session is up, and the gateway addresses to the border once it learns the anchor from the fabric.

How fast a failure is seen depends on the sessions involved. A DPU or router that loses the link to its neighbor sees it at once and withdraws the routes. A neighbor that stops answering with its link up is found when the BGP hold time of the session ends, or by BFD where the site enables it on that session. Tray DPUs learn about a GW DPU through the fabric, so they move when the fabric withdraws its routes.

A failover does not change a gateway's state. A GW DPU that stops reporting is shown as section 3.6 describes: the gateway keeps its state, and the message names the DPU and since when it is not confirmed.

### 3.12 API Surface

- `LoadBalancer`: `CreateLoadBalancer`, `UpdateLoadBalancer`, `FindLoadBalancerIds`, `FindLoadBalancersByIds`, `DeleteLoadBalancer`.
- `NatGateway`: `CreateNatGateway`, `FindNatGatewayIds`, `FindNatGatewaysByIds`, `DeleteNatGateway`.
- All nine have RBAC entries for `ForgeAdminCLI` and `SiteAgent`, and the admin CLI has commands for both objects.
- `LoadBalancerCreationRequest`, `LoadBalancerUpdateRequest` and `NatGatewayCreationRequest` carry `string tenant_organization_id`, the caller's organization. Find and delete take ids only, like the VPC's own RPCs.

```protobuf
message LoadBalancerListener {
  LoadBalancerProtocol protocol = 1;   // TCP or UDP
  uint32 port = 2;                     // on the VIP
  uint32 target_port = 3;              // on the backend; 0 on create means port
}

message LoadBalancerHealthCheck {
  LoadBalancerHealthCheckType type = 1;   // TCP or HTTP
  uint32 port = 2;
  string http_path = 3;                   // HTTP only
  uint32 interval_seconds = 4;            // default 5
  uint32 timeout_seconds = 5;             // default 5
  uint32 healthy_threshold = 6;           // default 3
  uint32 unhealthy_threshold = 7;         // default 2
}

message LoadBalancerConfig {
  common.VpcId vpc_id = 1;
  string address = 2;                     // the VIP, a /32
  repeated LoadBalancerListener listeners = 3;
  repeated common.InstanceId backend_instance_ids = 4;
  LoadBalancerHealthCheck health_check = 5;
}

message LoadBalancerStatus {
  LoadBalancerState state = 1;            // PENDING, READY, ERROR, DELETING
  repeated LoadBalancerBackendStatus backends = 2;
  optional string message = 3;
}

message LoadBalancerBackendStatus {
  common.InstanceId instance_id = 1;
  LoadBalancerBackendHealth health = 2;   // UNKNOWN, HEALTHY, UNHEALTHY
  string message = 3;
}

message NatGatewayConfig {
  common.VpcId vpc_id = 1;
  optional string address = 2;            // unset: each tray DPU uses its own egress address
  repeated string source_prefixes = 3;    // empty: every private prefix of the VPC, and the VPC's only gateway
}

message NatGatewayStatus {
  NatGatewayState state = 1;              // PENDING, READY, ERROR, DELETING
  optional string message = 2;
  repeated string announcing_dpu_ids = 3; // with an address: GW DPUs announcing it to the border now
}
```

Both objects also carry `id`, `metadata`, `version`, `created_at` and `updated_at`.

In a DPU's network config, a `TrayInternetLink` carries `load_balancers` (one `LoadBalancerRender` per load balancer the DPU's instance is a backend of, with `vip`, `backend_address`, `listeners` and `health_check`) and `nat_gateway` for distributed egress. A `GwVpc` carries one `NatGatewayRender` per gateway with an address, and `standby_prepend`, the number of times this GW DPU prepends its ASN for the VPC, which is 0 on the preferred GW DPU. A `NatGatewayRender` holds `source_prefixes` and `translate_address`. A `GwVpc` with a border session also carries `nat_anchor`. A tray DPU's interface in a VPC with gateway addresses carries them in `vpc_gw_addresses`, next to the VPC's public IPs in GW placement, which the DPU drops locally, and `vpc_nat_anchor`, which it originates. The DPU answers in `DpuNetworkStatus` with `applied_gw_config_version` and one `GwObjectStatus` per object, with `backend_healthy` set for load balancers.

### 3.13 Validation on Hardware

Each check must pass on a DPU before the milestone that introduces the behavior merges:

- **V1.** Listener and reply rules with port rewrite, both directions, staged in hardware, for TCP and for UDP.
- **V2.** The health check from HBN's namespace in the VPC's VRF reaches the backend from the instance's gateway address.
- **V3.** Withdrawal after a backend failure and announcement after recovery, seen at the leaf.
- **V4.** ECMP spread across three or more backends, and the share of flows moved when a backend leaves or joins.
- **V5.** NAT gateway with an address: instances of the VPC leave as the gateway address through the VPC's preferred GW DPU, for TCP, UDP and ICMP. With two internet groups, only the VPC's internet group renders the gateway.
- **V6.** NAT gateway without an address: each instance leaves as its DPU's egress address, and an instance with a public IP leaves as the public IP.

### 3.14 Compatibility and Migration

The `LoadBalancer` and `NatGateway` objects are new tables and RPCs. The fields they add to the DPU's network config and status are empty on every DPU that renders neither. A site without `public_ip_placement = "tray"` refuses load balancers and gateways without an address. A site with no `[[gw_dpus]]` refuses gateways with an address. `group`, `gw_max_vpcs_per_dpu`, `gw_max_nat_rules_per_dpu` and `gw_standby_prepend` are optional, and a site that sets no `group` has one group, `default`. At a site whose GW DPUs have a border session, every tray DPU of an FNN VPC renders a local blackhole for the anchor. One of a VPC that has a gateway with an address also exports it, with one local blackhole per gateway address. Every other tray DPU renders as before. At a site with GW DPUs, Core refuses a VPC prefix, a tenant site prefix or a public address that covers the anchor, and refuses to start with an `internet_routes` entry other than the default route, a slot address or a `site_fabric_prefixes` entry that covers it. The default route is allowed because a VRF does not resolve a static route's next hop through it. A site whose existing configuration covers it has to change it first. Roll out Core first, then the agents of the tray DPUs, then those of the GW DPUs: a GW DPU on the new agent announces a gateway address only once the tray DPUs originate the anchor.

### 3.15 Implementation Milestones

Each step is one or more pull requests. Each pull request touches at most two of the review domains in `AGENTS.md` and leaves the tree working on a site with no GW DPU configured. GW groups, placement and the GW DPU's network config come from milestone 4 of `vpc-public-ip.md`, and the order of a group's GW DPUs per VPC and the NAT anchor from the pull request that follows it.

1. This document.
2. Core: the `NatGateway` object, several gateways per VPC, its validation, its controller, the gateways in the GW DPU's network config, and the gateway addresses in the tray DPU's network config next to the anchor.
3. Agent: port translation on the GW DPU's internet slot, the gateway addresses on the border session, and the gateway /32s on the tray DPUs. Check V5.
4. Core and agent: distributed egress from `egress_pool`. This is milestone 7 of `vpc-public-ip.md` as well. Checks V6 here and V2, V3 there.
5. Core: the `LoadBalancer` object, its validation, its controller and the network config fields.
6. Agent: listener and reply rules. Check V1.
7. Agent and Core: health checks, announcement and withdrawal, backend health in the status. Checks V2, V3, V4.
8. REST API: tenant REST under `/v2` for `LoadBalancer` and `NatGateway`, with the same validation and status as the gRPC API. The paths follow the VPC resources, with `nico` as the default API name: `POST` and `GET` on `/v2/org/{org}/nico/load-balancer`, and `GET`, `PATCH` and `DELETE` on `/v2/org/{org}/nico/load-balancer/{loadBalancerId}`. A NAT gateway has `POST` and `GET` on `/v2/org/{org}/nico/nat-gateway`, and `GET` and `DELETE` on `/v2/org/{org}/nico/nat-gateway/{natGatewayId}`, since a gateway is replaced and never updated. The list endpoints filter by `vpcId`, like `/vpc-prefix`.

## 4. Technical Considerations

### 4.1 Security

- **Objects of another tenant.** Every create and every load balancer update names the caller's organization. Core refuses it unless that organization owns the VPC, and checks that each backend belongs to that organization and has an interface in the VPC.
- **Who announces the VIP.** The backend's DPU announces it, on the internet link only, and never into EVPN. The prefix list on the link permits only that DPU's own public addresses and VIPs.
- **The health check as a probe.** It targets only the backend's own address in the VPC and the configured port, from the instance's gateway address.
- **Overlapping VPCs.** Port translation for two VPCs with overlapping address space is never placed on one DPU, and the refusal never names the other VPC, which may belong to another tenant.
- **The gateway address.** It never enters EVPN: the tray DPUs keep their /32 to themselves and the GW DPUs drop it from the VRF's export into EVPN. The tray DPUs export only the anchor, which carries no traffic, so a VPC that imports this VPC's routes learns no route for the address. Every FNN VPC at the site drops the anchor on its own tray DPUs, so an instance cannot make two DPUs pass a packet to it back and forth. Toward the border a GW DPU announces only the gateway addresses of the slot's VPC, and from the border it accepts only its `internet_routes`.
- **GW DPUs.** They host no tenant. A VPC on a GW DPU imports its own route target and its GW route target, and exports only under the GW route target.

### 4.2 Observability

Per load balancer: the state, the message, and per backend the health and the DPU's last message. Per NAT gateway: the state and the message. Messages name the DPU an object waits for.

### 4.3 Scale

- A load balancer takes at most 64 backends. The leaf's ECMP width for one prefix has to cover the largest backend set, and the border's has to cover the leaves.
- Resilient hashing on the leaves in front of backend trays is a deployment prerequisite. Without it, every change to a backend set can move and break established connections to the healthy backends (section 1.3.1).
- A load balancer adds two rules per listener to each backend's DPU and nothing anywhere else, so capacity grows with the backends.
- A backend's link holds the load balancers of that backend in rule indices 30000 to 59999, 16 per load balancer.
- A tray DPU has one internet link per VPC of its instance, so `[tray_internet] vlans` caps the VPCs with a public IP, load balancer or distributed egress on one DPU.
- A NAT gateway with an address takes one internet slot per VPC on each GW DPU of the VPC's internet group. A GW DPU carries at most `gw_max_vpcs_per_dpu` routing instances for GW VPCs, and the site's capacity for VPCs with an internet slot is that number times the number of internet groups. The `internet_slots` of a GW DPU need only cover the VPCs of one group. A VPC's gateways all go through its preferred GW DPU, so their throughput and sessions are those of one GW DPU, and the VPCs of a group are spread evenly over its GW DPUs.
- Each gateway with an address adds one rule per source prefix and protocol and one static route on every GW DPU of the group, within `gw_max_nat_rules_per_dpu`, and one local /32 on every tray DPU of the VPC. The anchor is one route per VPC whatever its number of gateways, and a GW DPU holds one multipath group for it over the VPC's tray DPUs.
- Distributed egress takes one address from `egress_pool` per tray DPU and VPC.

### 4.4 Acceptance Criteria

1. A load balancer with three backends is `ready`, and clients reach the service through the VIP with new connections spread across all three.
2. A backend whose health check fails stops getting new connections, its health reads unhealthy, and on leaves with resilient hashing connections to the others continue.
3. A recovered backend is announced again after `healthy_threshold` passes.
4. Powering off a backend's host withdraws its route without a health check.
5. A backend that is the target of a public IP in the VPC, or a public IP on a backend, is refused.
6. A load balancer with no healthy backend reads `pending` with the reason in its message.
7. With a NAT gateway that has an address, instances of the VPC leave as the gateway address.
8. With a NAT gateway without an address, each instance leaves as its DPU's egress address, and an instance with a public IP leaves as the public IP.
9. A deleted load balancer or NAT gateway reads `deleting` until its DPUs dropped it, and its VPC cannot be deleted before that.
10. Sites without GW DPUs behave as before, and existing FNN tests pass unchanged.
11. A UDP listener delivers datagrams to a backend, and the replies leave from the VIP and the listener port.
12. At a site with two internet groups, VPCs that first need an internet slot are placed on the groups alternately, and only the GW DPUs of a VPC's internet group render its NAT gateway. When every internet group is at `gw_max_vpcs_per_dpu`, a create for a further VPC is refused with `RESOURCE_EXHAUSTED`. A gateway whose rules would take a GW DPU over `gw_max_nat_rules_per_dpu` is refused with `RESOURCE_EXHAUSTED` naming the GW DPU.
13. A VPC with two gateways on separate source prefixes leaves from each subnet as that subnet's gateway address. A gateway whose prefixes overlap another gateway of the VPC is refused, and so is a second gateway next to one without source prefixes.
14. Both GW DPUs of a group render the same gateways. For each VPC one of them is preferred, the choice is the same after Core restarts, and over many VPCs each GW DPU is preferred for about half. No setting names the preferred GW DPU.
15. The k-th standby's routes carry its ASN `gw_standby_prepend + k - 1` more times than the preferred one's, toward the tray DPUs and toward the border. Tray DPUs and border each use one path, through the preferred GW DPU, and in a group of three the second standby takes over only after the first is gone. Core refuses to start with a value outside 1 to 10.
16. No DPU exports a gateway /32 into EVPN, a GW DPU whose host runs no instance included, with or without route targets set per prefix in the VPC's routing profile, and the VPC's tray DPUs export the anchor. A GW DPU that learns the anchor from no tray DPU does not announce the gateway addresses to the border. A packet to the gateway address with no translation state is dropped at a tray DPU. A peered VPC learns the anchor and no route for the gateway addresses.
17. A GW DPU whose border session is down exports no default to the tray DPUs.
18. When the preferred GW DPU fails, loses its fabric side or loses its border side, the VPC's instances reach the internet through the standby with new connections, from the same gateway address.
19. When the preferred GW DPU returns, tray DPUs and border move back to it, and new connections go through it.
20. A link loss on the preferred GW DPU moves traffic without waiting for a timer. A neighbor that stops answering with its link up moves it when the BGP hold time ends, or when BFD reports the neighbor down.
21. At a site with GW DPUs, a VPC or network segment prefix or a tenant site prefix that covers `192.0.0.8` is refused, and Core refuses to start with an `internet_routes` entry other than the default, a slot address, a `site_fabric_prefixes` entry, a public, link or egress pool, or such a stored prefix that covers it. A public address of `192.0.0.8` is refused at every site, and a NAT gateway with an address in a VPC that is not FNN is refused.
22. In a VPC peered with a VPC that has a NAT gateway, a ping from an instance to `192.0.0.8` is dropped on the instance's own tray DPU and does not appear on any other DPU.
23. A gateway lists the GW DPUs that announce its address. With every border session of the group down it stays `ready` with an empty list, and the list fills again as the sessions return.
24. A gateway with an address whose source prefixes hold a load balancer backend is refused, and so is a backend inside such a gateway's prefixes. Gateways of both kinds on separate prefixes of one VPC both work: an instance under the one without an address leaves through its link, and an instance under the other through the GW DPUs.
25. A load balancer or NAT gateway create, or a load balancer update, that names an organization other than the VPC's owner is refused, and so is a backend of another organization.

## 5. Alternatives Considered

**A consumer load balancer on host BGP anycast.** The right answer for internal VIPs, and it stays. Section 2.2 lists what it does not cover: backends with private addresses and health checked from outside the host.

**Central load-balancer appliances.** Every flow hairpins through a shared component that has to be sized, made redundant and kept in sync, while each backend's DPU already sits in its path.

**One object per backend.** A load balancer could be built from one object per backend, each with its own listeners and health check. With one object for the whole load balancer, every backend renders the same listeners and the same health check by construction, one version guards concurrent changes to the backend set, and one status reports the whole set. The per-backend form stays possible as later work.

**Direct server return.** Replies skip translation, but the backend must hold the VIP on its own interface, which is host configuration NICo does not own.

**Connection tracking in place of reply rules.** Fewer rules, but HBN does not undo a destination translation from connection state.

**Translating a NAT gateway to the GW slot's own address.** It saves an address, but HBN sends every packet to the translate address through NAT's connection tracking, so the GW DPU's own sessions on the slot, the border BGP session among them, would be dropped. The gateway therefore has an address of its own.

**The same address on both GW DPUs, both active.** No path is prepended and traffic uses both GW DPUs. The tray DPUs hash a connection on its private addresses, and the border hashes the replies on the translated ones, so the two choices are unrelated. About half of the connections come back to the GW DPU that holds no state for them and fail.

**One address per GW DPU, both active.** Each GW DPU translates to an address of its own and announces only that one, so replies always return to the GW DPU that holds the connection. It works, and the loss of a GW DPU then resets only the connections that went through it. A VPC would leave from two addresses, though, and that changes what a customer has to allow-list. It stays in later work as an opt-in.

**Conditional advertisement of the gateway address.** The GW DPU would originate the address itself and announce it to the border under an `advertise-map` with an `exist-map` that looks for a route from the tray DPUs. The condition is not evaluated again when routes imported from EVPN come and go, so the address can stay withdrawn after the tray DPUs are back.

**The tray DPUs originate each gateway /32.** Each tray DPU would export the gateway addresses into EVPN, and the GW DPU would pass them on to the border. A VPC that imports this VPC's route target, a peered VPC among them, would then learn a blackhole for each gateway address, and its replies to connections from the gateway's VPC would be dropped. The border would also see the fabric's ASNs and the EVPN extended communities on the address.

**Deny rows for the gateway addresses in the EVPN session's outbound policy.** A tray DPU already filters what it sends to the route servers there, and the rows would sit next to the others. A GW DPU whose host runs no instance is rendered without that policy, though, and would export each gateway /32 to every DPU that imports the VPC's routes. The route map on the VRF's export is rendered with the VPC, so every GW DPU has it.

**A route map of its own for the gateway addresses on the VRF's export.** A VRF takes a single route map on its export into EVPN, and a routing profile with route targets per prefix already puts `EXPORT_RT_<vrf>_V4` there, so the deny is a rule in that map.

**A static route through a tray DPU's own address.** The GW DPU would route the address to a next hop that only the tray DPUs announce, such as a host route of one of them. The route would follow one tray DPU and not the VPC. The anchor is announced by all of them, and the packets that no connection takes are dropped by the local /32 on whichever tray DPU they reach, so they do not loop back through the default.

## 6. Relationship to Other Work

- **[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).** The tracking issue, for its load-balancer and NAT-gateway items.
- **VPC public IPs (`vpc-public-ip.md`).** Defines tray placement, the internet link, the GW DPUs' internet slot and the hold on a released address, which this design uses.
- **VPC interconnect.** Neither object depends on it. A VPC's interconnect attachments are rendered on its interconnect group, which is the group of its NAT gateway only when that group serves both functions.
- **VPC endpoint services.** A service's backends are rendered like a load balancer's, on a service link, with the same listener and health check messages.
- **BGP peering from hosts.** Unchanged, and still the way to build internal VIPs.

## 7. Later Work

- A hold-down that delays the announcement of a recovered backend.
- One address per GW DPU with every GW DPU of the group active, as an opt-in for a VPC that accepts leaving from two addresses.
- Moving a VPC from one GW group to another.
- A VPC field that creates and removes the NAT gateway.
- A dedicated route target for the gateway's default route.
- A per-backend `announced` field next to `health`.
- The health check's source address in the status.
- A health check over UDP.
- Per-backend objects that a consumer manages itself, without a `LoadBalancer` object.
- A load balancer as the target of a VPC endpoint service.
- Metrics for health transitions and withdrawal time.

## 8. Open Questions

1. **Health check over UDP.** A load balancer with UDP listeners is checked over TCP or HTTP. Should NICo add a check over UDP, and what counts as a pass for a protocol with no handshake?
2. **Public IP on a backend.** If HBN later keeps the order of one-to-one rules, the first constraint in section 3.7 can be lifted. Is refusing the right interim?
3. **No healthy backend.** Withdraw the VIP, as designed, or announce it from every backend so clients reach something?
4. **Agent stops on a backend's DPU.** Should the announcement be tied to something that expires without the agent?
5. **Health-check source.** Should Core add an allow rule for it to the backend's security group?
6. **Several GW DPUs.** Settled. Both GW DPUs of the VPC's group render a NAT gateway with the same address, one of them is preferred for the VPC, and the other is standby (section 3.11).
7. **The AS path toward the border.** Settled. The GW DPU originates the gateway address from its own static route, so the border sees a path of one AS, the GW DPU's (section 3.11.2).
8. **A DPU added to a group.** The order depends only on the VPC id and the DPU ids, so a GW DPU that joins a group becomes the preferred one for part of the group's existing VPCs, and those VPCs move to it once its sessions are up. Should a VPC keep the preferred GW DPU it had, and only new VPCs count the new DPU?
9. **Groups of more than two.** Settled. Each standby prepends by its place in the order, so two standbys never tie once the preferred GW DPU is gone (section 3.11.1).
