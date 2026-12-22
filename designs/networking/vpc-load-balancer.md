# VPC Load Balancing and Shared NAT Gateway

## Software Design Document

Revision history: 0.1 (2026-12-10), first draft. 0.2 (2026-12-11), the NAT gateway's dependency on the interconnect design is stated, a load balancer's state follows its bindings, and fixes from review. 0.3 (2026-12-20), the load balancer is an object of its own, the NAT gateway is rendered on the edge DPUs or on each tray, and a lifecycle section is added. 0.4 (2026-12-21), edge DPUs form groups, a VPC lives on one group, and `edge_max_vpcs_per_dpu` bounds the VPCs on an edge DPU. 0.5 (2026-12-22), edge DPUs join and leave groups as the interconnect design now describes, a DPU that left the site is waited for until it reports or is fenced, addresses stay out of the egress and link pools, and `internet_routing_profiles` applies.

Statements about current behavior describe `main` at commit `348bb003924d4dca35755f9477054b05b220c8eb`.

Requirement: [#10319](https://github.com/dsx-ai-factory/infra-controller/issues/10319), split out of [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).

## Summary

- An internet-facing L4 load balancer is a `LoadBalancer` object: one VIP, up to 8 listeners, up to 64 backend instances of one VPC, and one health check.
- Each backend's own DPU translates the VIP to its backend, sends the replies back from the VIP, checks the backend, and announces the VIP to the leaf only while the check passes. The leaf spreads clients across the DPUs that announce the VIP. No device is shared between backends.
- A load balancer is `ready` while at least one backend's DPU has the rules staged and announces the VIP. With no healthy backend it reads `pending`, with the reason in its status message.
- Internal VIPs stay with host BGP anycast, which NICo already supports.
- A `NatGateway` gives a VPC outbound port translation, one per VPC. With an `address` the edge DPUs of the VPC's edge group translate the whole VPC to that one address. Without an `address` each tray DPU translates its own instance to an egress address of its own.

## 1. Introduction

Inside a VPC, NICo already provides the load-balancing primitive: a host runs a BGP speaker, announces an anycast VIP to its DPU, and the fabric spreads traffic across every host that announces it. This design leaves that unchanged.

The internet-facing case is different. A client sends to a public VIP, something has to translate the VIP to a backend's private address, the replies have to leave from the VIP, and a backend that is down has to stop receiving traffic. For a bare-metal backend that keeps a private address, translation has to happen on the DPU in front of it, and only NICo configures HBN and the uplinks there. A consumer has no way to add those rules through NICo's API.

On [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) the maintainers' position was that NICo provides primitives, host BGP anycast among them, and consumers build load balancers on them. Anycast is the right primitive for internal VIPs. It cannot serve a VIP from backends with private addresses, and it leaves health with the tenant's hosts (section 2.2). What a consumer needs there is translation and a health-conditional announcement on each backend's DPU, and only NICo can provide that. This design provides it as the `LoadBalancer` object.

### 1.1 Purpose

1. Define the `LoadBalancer` object: its fields, its validation rules and its states.
2. Describe what a backend's DPU renders for it: listener rules, reply rules, the health check and the announcement.
3. Show how a controller keeps a load balancer in step with a changing backend set.
4. Define the `NatGateway` object and its two placements.

### 1.2 Definitions

- **VIP.** The load balancer's `address`: a single IPv4 host address that clients reach.
- **Listener.** A protocol, TCP or UDP, a port on the VIP and the backend port it goes to. `TCP 443 to 8443` sends VIP port 443 to port 8443 on the backend.
- **Backend.** An instance in `backend_instance_ids`. Its DPU translates for it, checks it and announces the VIP for it.
- **Health check.** A TCP connect or an HTTP GET that the backend's DPU sends to its own backend on an interval, with a healthy and an unhealthy threshold.
- **Internet link.** A tray DPU's uplink sub-interface toward the leaf's internet VRF for one VPC, with an eBGP session to the leaf. The document `vpc-public-ip.md` defines it.
- **Edge DPU.** A DPU listed in `[[edge_dpus]]`. It hosts no tenant and carries edge services for the VPCs of its group.
- **Edge group.** The edge DPUs that share a `group` name in `[[edge_dpus]]`, typically two. They back each other up. A VPC with an edge service lives on one group: a NAT gateway with an address holds the VPC's internet slot on every edge DPU of its VPC's group, and only they render it.

### 1.3 Scope

In scope: internet-facing IPv4 VIPs with TCP and UDP listeners, backends in the VIP's VPC, TCP and HTTP health checks, and the NAT gateway in both placements.

Out of scope: internal VIPs (host BGP anycast), SCTP listeners, TLS termination and anything above layer 4, session affinity, backends in other VPCs, and IPv6.

#### 1.3.1 Assumptions, Constraints, Dependencies

- Load balancers need public IPs placed on the trays: `public_ip_placement = "tray"` with a `[tray_internet]` section. The document `vpc-public-ip.md` defines both, the internet link, and the hold on a released address.
- HBN one-to-one translation with port rewrite. HBN does not undo a destination translation from connection state, so each listener needs an explicit reply rule.
- HBN gives every one-to-one translation the same priority. A backend therefore cannot also be the target of a public IP in the same VPC (section 3.7).
- HBN keeps port translation state in one connection-tracking zone for the whole DPU. Core never places port translation for two VPCs with overlapping address space on one DPU (section 3.9).
- A NAT gateway with an `address` needs at least one edge DPU, and an edge group with room for the VPC (section 3.10). A NAT gateway without one needs tray placement and `[tray_internet] egress_pool`.
- The leaf's internet VRF does ECMP across tray ports with enough paths for the largest backend set (section 3.4).

## 2. System Architecture

### 2.1 Where Each Edge Service Lives

The focused boxes carry the load-balancer listeners and distributed egress on each host's own DPU, and the NAT gateway with an address on the edge DPUs.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    hosts["Tenant hosts<br/>bastion-1, db-1, web-1 to web-3"]
    dpu["Each host's own DPU<br/>load-balancer listeners, distributed egress<br/>(this document), public IPs"]
    edge["Edge DPUs<br/>NAT gateway with an address<br/>(this document)"]
    leaf["Leaf internet VRF<br/>same configuration on every tray port"]
    border["Border"]
    inet(("Internet"))
    hosts --> dpu
    dpu -->|"internet link, eBGP"| leaf
    dpu <-->|"EVPN"| edge
    leaf --> border
    edge -->|"internet slot"| border
    border --> inet
    classDef focus stroke-width:3px
    class dpu,edge focus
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

## 3. Detailed Design

### Part A: Load Balancing

### 3.1 The LoadBalancer Object

The running example, as a `LoadBalancerCreationRequest` (ids shown as plain strings):

```json
{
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

The caller supplies the VIP in `address`. It is a single IPv4 host address (/32) and must differ from every public IP, every NAT gateway address and every other load balancer's VIP, and lie outside `egress_pool` and `link_pool`. An address that another VPC released a short while ago is refused until its hold ends (section 3.6).

A load balancer takes 1 to 8 listeners. Each has a protocol, TCP or UDP, a `port` from 1 to 65535, and a `target_port`. A `target_port` of 0 on create means the same as `port`, and it is always set on read. Within one load balancer a protocol and port appears once, and a protocol and target port appears once.

`backend_instance_ids` holds at most 64 instances, none twice. Each must exist, belong to the VPC's tenant and have an interface in the VPC. The backend's address is the instance's IPv4 address in the VPC, so the object carries no private address. A load balancer may be created with no backends and filled later.

The health check is one per load balancer and every backend's DPU runs it. Zero values on create take the defaults: type TCP, `port` from the first TCP listener's `target_port`, a 5 second interval, a 5 second timeout, healthy after 3 passes in a row, unhealthy after 2 failures in a row. The check is a TCP connect or an HTTP request, so a load balancer with only UDP listeners must name the TCP port its backends answer on. The interval is 1 to 300 seconds, the timeout is 1 second up to the interval, and each threshold is 1 to 10. An HTTP check needs an `http_path` that starts with `/`. A TCP check takes no path.

`UpdateLoadBalancer` replaces the listeners, the backends and the health check in one call. The VIP and the VPC never change. `if_version_match` refuses the update if the load balancer changed since that version was read. Deleting an instance removes it from the backends of every load balancer that has it.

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
%%{init: {"sequence": {"actorMargin": 30, "width": 130}}}%%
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

The leaf's hashing mode is a site prerequisite set at leaf commissioning. NICo does not configure it.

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

Core sends each DPU its edge configuration with a version. The DPU reports the version it applied and a status per object it renders. A NAT gateway is `ready` when every DPU that renders it reported it applied. A load balancer is `ready` when at least one backend's DPU reported the rules staged and the VIP announced, which needs a healthy backend.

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

A DPU whose last report is older than `edge_report_stale_after` (default 3 minutes) does not change an object's state. A load balancer stays `ready` while another backend's DPU still reports it `ready`. When every DPU that reported it `ready` went quiet, it keeps its state and the message reads "not confirmed since 2026-12-20T10:15:00Z: DPU fm100ds... stopped reporting". The health of a backend on a quiet DPU reads unknown, with the message "its DPU stopped reporting; healthy at 2026-12-20T10:15:00Z".

Delete marks the object and takes it off the DPUs. It reads `deleting` with a message such as "waiting for DPU fm100ds... to drop 203.0.113.40" until every DPU dropped it. Then the row is removed. A DPU that left the site is still waited for, until it reports or the operator records it fenced with `dpu fenced` (section 3.7 of [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)). Deleting an object twice changes nothing.

A released VIP or gateway address is held from other VPCs until every DPU dropped it and `public_address_reuse_delay` (default 5 minutes) has passed since the release. A create in another VPC during the hold is refused with "address 203.0.113.40 was released a short while ago and cannot be taken yet". The same VPC can take the address again at once.

A VPC cannot be deleted while a load balancer or NAT gateway of it exists or is still being removed from its DPUs.

### 3.7 Constraints

- **No public IP on a backend.** HBN gives every one-to-one translation the same priority, so a public IP's translation would take the load balancer's replies. Core refuses a backend that is the target of a public IP in the same VPC, and refuses a public IP whose target is a backend of a load balancer in that VPC.
- **A backend port answers for one listener.** Two listeners of one load balancer cannot share a protocol and `target_port`. A listener whose protocol and `target_port` another load balancer already sends to on one of the same backends is refused with "give the listener another target port". The reply rule matches on the backend's port alone (section 3.2).
- **One VPC.** Every backend has an interface in the load balancer's VPC and belongs to the VPC's tenant.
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
| Agent stops on a backend's DPU | The DPU stops reporting. After `edge_report_stale_after` the backend's health reads unknown (open question 4). |
| Backend instance deleted | It is removed from the load balancer's backends. |
| HBN refuses the rules on one DPU | That DPU reports an error and the load balancer reads `error` with HBN's message. |

### Part B: NAT Gateway

### 3.9 When to Use It

A `NatGateway` gives a VPC's instances outbound port translation. A VPC has at most one. It has two placements, chosen by whether the request carries an `address`.

With an `address`, the VPC leaves with one stable address, for example because a partner allow-lists it:

```json
{
  "vpc_id": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
  "address": "203.0.113.50/32",
  "metadata": { "name": "acme-egress" }
}
```

The address is a single IPv4 host address and must differ from every public IP, every other gateway address and every load balancer VIP, and lie outside `egress_pool` and `link_pool`. The site needs at least one edge DPU. Create assigns the VPC an internet slot on every edge DPU of its group. A VPC that holds no edge slot yet is placed on a group first, and the create is refused with `RESOURCE_EXHAUSTED` when every group is at `edge_max_vpcs_per_dpu` (section 3.10).

Without an `address`, egress is distributed: each tray DPU translates its own instance to an egress address the site picks for that DPU and VPC from `[tray_internet] egress_pool`. This needs `public_ip_placement = "tray"` and an `egress_pool`. Without them a request with no address is refused.

`source_prefixes` limits either kind to the listed IPv4 prefixes, each inside a private prefix of the VPC. Instances outside them get no egress from the gateway. Left empty, the gateway translates every private prefix of the VPC.

HBN keeps port translation state in one connection-tracking zone for the whole DPU. Core therefore never sends a DPU port translation for a VPC that overlaps another VPC translated on it. A gateway with an address is refused when the VPC's address space overlaps another VPC that has one. A VPC that shares address space with any other VPC gets no edge slot, so it cannot have a gateway with an address. A gateway without an address is refused when the VPC overlaps another VPC of one of its instances. A new VPC prefix that would create such an overlap is refused too. The network config repeats the check for every DPU. When it fails, the DPU gets no port translation for that VPC and the gateway reads `error`, "DPU fm100ds...: port translation is off on this DPU: the VPC's address space overlaps another VPC that is translated on the same DPU". The message never names the other VPC.

The RPCs are `CreateNatGateway`, `FindNatGatewayIds`, `FindNatGatewaysByIds` and `DeleteNatGateway`. A gateway is replaced by deleting it and creating a new one.

### 3.10 Where It Is Rendered

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 240}}}%%
flowchart TB
    subgraph a["With an address"]
        h1["db-1 10.20.1.20"]
        t1["db-1's DPU"]
        e1["Edge DPU: VPC routing instance<br/>port translation<br/>to 203.0.113.50"]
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

**With an address.** Every edge DPU of the VPC's edge group renders the gateway, with the same address. Edge DPUs of other groups do not render it. An edge DPU carries the VPC as the VPC's own routing instance, with the same L3 VNI, importing and exporting the VPC's own route target. At a site without `[edge_route_target]` a VPC peered with this one imports that target and learns the edge DPU's `internet_routes` with it. With the section the edge DPU exports under the VPC's edge route target, which a peered VPC never imports (section 3.3 of the interconnect design, [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)). The VPC's internet slot is an uplink sub-interface in that instance toward the border. The edge DPU's `internet_routes`, for example `0.0.0.0/0`, are static routes through the slot and are redistributed into the VPC's EVPN routes, so the VPC's tray DPUs send outside traffic to the edge DPU. On the slot, the edge DPU translates the VPC's private prefixes to the gateway address with ports 1024 to 65535, one rule per source prefix and protocol for TCP, UDP and ICMP. Prefixes of the VPC carved from routable site prefixes leave untranslated. The border routes the gateway address to the edge DPU like a public IP. The gateway address is never the slot's own address.

The gateway is `ready` when every edge DPU of the VPC's group reported the rules staged. A deleted gateway is waited for on those DPUs only. A change to a VPC in one group does not change the edge config or its version on an edge DPU of another group.

**Without an address.** A tray DPU gets an egress address for a VPC when its instance has an interface in the VPC and the instance's address is inside the gateway's prefixes. The DPU gets an internet link for the VPC if it has none, translates its instance's /32 to the egress address with the same port range and protocols, and announces the egress address /32 to the leaf on the link. Replies come back to the DPU that holds the connection. The port translation rules are numbered after the one-to-one rules, so an instance with a public IP keeps leaving with it. Instances and gateways can come and go in any order: each DPU's egress addresses follow the VPCs of its instance.

The gateway is `ready` when every tray DPU that holds an egress address for the VPC reported the rules staged. While no instance of the VPC needs it, it reads `pending`, "no instance of the VPC needs it yet", and is never late. A DPU that needs an egress address and finds no free link VLAN or pool address puts the gateway in `error`, "no internet link or egress address left for DPU fm100ds...", until a later request succeeds.

Deleting a gateway without an address reads `deleting`, "waiting for DPU fm100ds... to drop its egress address", until the tray DPUs dropped theirs.

A site configures the two placements like this:

```toml
public_ip_placement = "tray"
edge_max_vpcs_per_dpu = 20

[tray_internet]
vlans = [3901, 3902, 3903, 3904]
link_pool = "100.127.0.0/24"
peer_asn = 65100
egress_pool = "203.0.113.128/25"

[[edge_dpus]]
dpu_machine_id = "fm100ds..."
group = "a"
internet_routes = ["0.0.0.0/0"]
border_asn = 65001

[[edge_dpus.internet_slots]]
uplink = "p0_if"
vlan_id = 3001
address = "198.51.100.1/31"
gateway = "198.51.100.0"
```

**Edge groups.** Each `[[edge_dpus]]` entry has an optional `group`, a name of 1 to 32 letters, digits, `-` or `_`, and `default` when absent. Edge DPUs with the same group back each other up, and a group is typically two edge DPUs. A VPC with an edge service lives on exactly one group: all its edge slots are on that group's edge DPUs, and only they render it. Core chooses the group when the VPC takes its first edge slot. It takes the group with the fewest VPCs among those where every edge DPU carries fewer than `edge_max_vpcs_per_dpu` VPCs and has a free slot of the kind needed, the first by name among equals. The VPC stays on that group until its last edge slot is released. Each slot assignment records the group it was taken in, and the VPC's group is the one on its assignments.

`edge_max_vpcs_per_dpu` is a site setting from 1 to 1000 that bounds the routing instances one edge DPU carries. The default of 20 matches the number of routing instances the DPU software is validated for, and a site whose DPU software is validated for more raises it. When every group has an edge DPU at that number, a create that needs a VPC's first edge slot is refused with `RESOURCE_EXHAUSTED`, and the message says an edge group must be added. When a group has room but one of its edge DPUs has no free slot, the create is refused with `FAILED_PRECONDITION`, "edge DPU fm100ds... has no free internet slot".

A site grows by adding a group: two more edge DPUs with their slots. Existing VPCs do not move. With groups `a` and `b` of two edge DPUs each and `edge_max_vpcs_per_dpu = 20`, the first VPC with an edge service goes to `a`, the second to `b`, and so on. The site carries 40 such VPCs, and the create for the 41st is refused until the operator adds group `c`. A site that sets no `group` has one group, `default`, and every edge DPU carries every VPC with an edge service, up to that number.

Edge DPUs join and leave groups as section 3.1.1 of the interconnect design ([#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)) describes. A DPU added to a group takes slots for the group's VPCs when Core starts. A DPU that leaves keeps its slots until it reports or is fenced. Core refuses to start when a DPU that holds slots is configured under another group.

### 3.11 API Surface

- `LoadBalancer`: `CreateLoadBalancer`, `UpdateLoadBalancer`, `FindLoadBalancerIds`, `FindLoadBalancersByIds`, `DeleteLoadBalancer`.
- `NatGateway`: `CreateNatGateway`, `FindNatGatewayIds`, `FindNatGatewaysByIds`, `DeleteNatGateway`.
- All nine have RBAC entries for `ForgeAdminCLI` and `SiteAgent`, and the admin CLI has commands for both objects.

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
  repeated string source_prefixes = 3;    // empty: every private prefix of the VPC
}

message NatGatewayStatus {
  NatGatewayState state = 1;              // PENDING, READY, ERROR, DELETING
  optional string message = 2;
}
```

Both objects also carry `id`, `metadata`, `version`, `created_at` and `updated_at`.

In a DPU's network config, a `TrayInternetLink` carries `load_balancers` (one `LoadBalancerRender` per load balancer the DPU's instance is a backend of, with `vip`, `backend_address`, `listeners` and `health_check`) and `nat_gateway` for distributed egress. An `EdgeVpc` carries `nat_gateway` for a gateway with an address. A `NatGatewayRender` holds `source_prefixes` and `translate_address`. The DPU answers in `DpuNetworkStatus` with `applied_edge_config_version` and one `EdgeObjectStatus` per object, with `backend_healthy` set for load balancers.

### 3.12 Validation on Hardware

Each check must pass on a DPU before the milestone that introduces the behavior merges:

- **V1.** Listener and reply rules with port rewrite, both directions, staged in hardware, for TCP and for UDP.
- **V2.** The health check from HBN's namespace in the VPC's VRF reaches the backend from the instance's gateway address.
- **V3.** Withdrawal after a backend failure and announcement after recovery, seen at the leaf.
- **V4.** ECMP spread across three or more backends, and the share of flows moved when a backend leaves or joins.
- **V5.** NAT gateway with an address: instances of the VPC leave as the gateway address through an edge DPU of the VPC's group, for TCP, UDP and ICMP. With two edge groups, only the VPC's group renders the gateway.
- **V6.** NAT gateway without an address: each instance leaves as its DPU's egress address, and an instance with a public IP leaves as the public IP.

### 3.13 Compatibility and Migration

The `LoadBalancer` and `NatGateway` objects are new tables and RPCs. The fields they add to the DPU's network config and status are empty on every DPU that renders neither. A site without `public_ip_placement = "tray"` refuses load balancers and gateways without an address. A site with no `[[edge_dpus]]` refuses gateways with an address. `group` and `edge_max_vpcs_per_dpu` are optional, and a site that sets no `group` has one group, `default`. Nothing existing changes.

### 3.14 Implementation Milestones

Each step is its own pull request, touches at most two of the review domains in `AGENTS.md`, and leaves the tree working on a site with no edge configuration.

1. This document.
2. Core: the `NatGateway` object, its validation, its controller, edge groups and the edge DPU's network config.
3. Agent: port translation on the edge DPU's internet slot. Check V5.
4. Core and agent: distributed egress from `egress_pool`. Check V6.
5. Core: the `LoadBalancer` object, its validation, its controller and the network config fields.
6. Agent: listener and reply rules. Check V1.
7. Agent and Core: health checks, announcement and withdrawal, backend health in the status. Checks V2, V3, V4.

## 4. Technical Considerations

### 4.1 Security

- **Backends of another tenant.** Core checks on every create and update that each backend belongs to the VPC's tenant and has an interface in the VPC.
- **Who announces the VIP.** The backend's DPU announces it, on the internet link only, and never into EVPN. The prefix list on the link permits only that DPU's own public addresses and VIPs.
- **The health check as a probe.** It targets only the backend's own address in the VPC and the configured port, from the instance's gateway address.
- **Overlapping VPCs.** Port translation for two VPCs with overlapping address space is never placed on one DPU, and the refusal never names the other VPC, which may belong to another tenant.
- **Edge DPUs.** They host no tenant. A VPC on an edge DPU imports and exports only its own route target and, at a site with `[edge_route_target]`, its edge route target.

### 4.2 Observability

Per load balancer: the state, the message, and per backend the health and the DPU's last message. Per NAT gateway: the state and the message. Messages name the DPU an object waits for.

### 4.3 Scale

- A load balancer takes at most 64 backends. The leaf's ECMP width for one prefix has to cover the largest backend set, and the border's has to cover the leaves.
- A load balancer adds two rules per listener to each backend's DPU and nothing anywhere else, so capacity grows with the backends.
- A backend's link holds the load balancers of that backend in rule indices 30000 to 59999, 16 per load balancer.
- A tray DPU has one internet link per VPC of its instance, so `[tray_internet] vlans` caps the VPCs with a public IP, load balancer or distributed egress on one DPU.
- A NAT gateway with an address takes one internet slot per VPC on each edge DPU of the VPC's group. An edge DPU carries at most `edge_max_vpcs_per_dpu` routing instances for edge VPCs, and the site's edge VPC capacity is that number times the number of groups. The `internet_slots` of an edge DPU need only cover the VPCs of one group. A gateway's throughput and sessions are those of its group's edge DPUs.
- Distributed egress takes one address from `egress_pool` per tray DPU and VPC.

### 4.4 Acceptance Criteria

1. A load balancer with three backends is `ready`, and clients reach the service through the VIP with new connections spread across all three.
2. A backend whose health check fails stops getting new connections, its health reads unhealthy, and connections to the others continue.
3. A recovered backend is announced again after `healthy_threshold` passes.
4. Powering off a backend's host withdraws its route without a health check.
5. A backend that is the target of a public IP in the VPC, or a public IP on a backend, is refused.
6. A load balancer with no healthy backend reads `pending` with the reason in its message.
7. With a NAT gateway that has an address, instances of the VPC leave as the gateway address.
8. With a NAT gateway without an address, each instance leaves as its DPU's egress address, and an instance with a public IP leaves as the public IP.
9. A deleted load balancer or NAT gateway reads `deleting` until its DPUs dropped it, and its VPC cannot be deleted before that.
10. Sites without edge configuration behave as before, and existing FNN tests pass unchanged.
11. A UDP listener delivers datagrams to a backend, and the replies leave from the VIP and the listener port.
12. At a site with two edge groups, VPCs that take their first edge service are placed on the groups alternately, and only the edge DPUs of a VPC's group render its NAT gateway. When every group is at `edge_max_vpcs_per_dpu`, a create for a further VPC is refused with `RESOURCE_EXHAUSTED`.

## 5. Alternatives Considered

**A consumer load balancer on host BGP anycast.** The right answer for internal VIPs, and it stays. Section 2.2 lists what it does not cover: backends with private addresses and health checked from outside the host.

**Central load-balancer appliances.** Every flow hairpins through a shared component that has to be sized, made redundant and kept in sync, while each backend's DPU already sits in its path.

**One object per backend.** A load balancer could be built from one object per backend, each with its own listeners and health check. With one object for the whole load balancer, every backend renders the same listeners and the same health check by construction, one version guards concurrent changes to the backend set, and one status reports the whole set. The per-backend form stays possible as later work.

**Direct server return.** Replies skip translation, but the backend must hold the VIP on its own interface, which is host configuration NICo does not own.

**Connection tracking in place of reply rules.** Fewer rules, but HBN does not undo a destination translation from connection state.

**Translating a NAT gateway to the edge slot's own address.** It saves an address, but HBN sends every packet to the translate address through NAT's connection tracking, so the edge DPU's own sessions on the slot, the border BGP session among them, would be dropped. The gateway therefore has an address of its own.

## 6. Relationship to Other Work

- **[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).** The tracking issue, for its load-balancer and NAT-gateway items.
- **VPC public IPs (`vpc-public-ip.md`).** Defines tray placement, the internet link, the edge DPUs' internet slot and the hold on a released address, which this design uses.
- **VPC interconnect.** Neither object depends on it. A VPC's interconnect attachments are rendered on the same edge group as its NAT gateway.
- **VPC endpoint services.** A service's backends are rendered like a load balancer's, on a service link, with the same listener and health check messages.
- **BGP peering from hosts.** Unchanged, and still the way to build internal VIPs.

## 7. Later Work

- A hold-down that delays the announcement of a recovered backend.
- A preferred edge DPU for a gateway with an address.
- Moving a VPC from one edge group to another.
- A VPC field that creates and removes the NAT gateway.
- A dedicated route target for the gateway's default route.
- A per-backend `announced` field next to `health`.
- The health check's source address in the status.
- A health check over UDP.
- Per-backend objects that a consumer manages itself, without a `LoadBalancer` object.
- A load balancer as the target of a VPC endpoint service.
- REST resources for load balancers and NAT gateways.
- Metrics for health transitions and withdrawal time.

## 8. Open Questions

1. **Health check over UDP.** A load balancer with UDP listeners is checked over TCP or HTTP. Should NICo add a check over UDP, and what counts as a pass for a protocol with no handshake?
2. **Public IP on a backend.** If HBN later keeps the order of one-to-one rules, the first constraint in section 3.7 can be lifted. Is refusing the right interim?
3. **No healthy backend.** Withdraw the VIP, as designed, or announce it from every backend so clients reach something?
4. **Agent stops on a backend's DPU.** Should the announcement be tied to something that expires without the agent?
5. **Health-check source.** Should Core add an allow rule for it to the backend's security group?
6. **Several edge DPUs.** Both edge DPUs of the VPC's group render a NAT gateway with an address, with the same address. Should one edge DPU be preferred?
