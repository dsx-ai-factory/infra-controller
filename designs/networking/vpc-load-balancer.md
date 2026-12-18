# VPC Load Balancing on Public IP Bindings

## Software Design Document

Revision history: 0.1 (2026-12-10), first draft. 0.2 (2026-12-11), the NAT gateway's dependency on the interconnect design is stated, a load balancer's state follows its bindings, and fixes from review.

Statements about current behavior describe `main` at commit `348bb003924d4dca35755f9477054b05b220c8eb`.

Requirement: [#10319](https://github.com/dsx-ai-factory/infra-controller/issues/10319), split out of [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).

## Summary

- An internet-facing L4 load balancer needs no new datapath. It is one public IP with a **listener binding** on each backend instance, announced only while a health check from that backend's own DPU passes. Both are part of the binding primitive in the public IP design.
- Each backend's own DPU translates the VIP to its backend and sends the replies back from the VIP. The fabric spreads clients across the DPUs that announce the VIP. There is no appliance, no shared state, and capacity grows with the backends.
- A consumer can build a load-balancer product from bindings alone, for example a Kubernetes service controller that keeps one binding per node with a ready endpoint. NICo can also offer a thin `LoadBalancer` object that manages the bindings itself. That choice is open question 1 and does not change the datapath.
- Internal VIPs stay with host BGP anycast, which NICo already supports, and so do internet VIPs whose backends hold the public address themselves.
- An optional shared NAT gateway gives a VPC's hosts without bindings one stable egress address from a dedicated edge pair, active/standby. One address needs one place for its state, so it is the one service here that needs more than bindings and the one that fails over. Leaving it out affects nothing else.

## 1. Introduction

Inside a VPC, NICo already provides the load-balancing primitive: a host runs a BGP speaker, announces an anycast VIP to its DPU, and the fabric spreads traffic across every host that announces it. This design leaves that unchanged.

The internet-facing case is different. A client sends to a public VIP, something has to translate the VIP to a backend's private address, the replies have to leave from the VIP, and a backend that is down has to stop receiving traffic. For a bare-metal backend that keeps a private address, translation has to happen on the DPU in front of it, and only NICo configures HBN and the uplinks there. A consumer has no way to add those rules through NICo's API.

On [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) the maintainers' position was that NICo provides primitives, host BGP anycast among them, and consumers build load balancers on them. Anycast is the right primitive for internal VIPs, and it serves internet clients when every backend holds the public address itself. It cannot serve a VIP from backends with private addresses, and it leaves health and the public route with the tenant's hosts (section 2.2). What a consumer needs there is translation and a health-conditional announcement on each backend's DPU, and only NICo can provide that. This design provides it as the listener binding, defined in the public IP design. Sections 3.1 to 3.4 show that a load balancer is just those bindings on several instances. Section 3.5 shows a consumer building one, and section 3.6 describes the optional NICo object for tenants without a consumer.

### 1.1 Purpose

1. Show how listener bindings and health-conditional announcement form a distributed L4 load balancer, and pin down the details the public IP design leaves to this one: listener rules, health checks, hold-down, flow stability.
2. Show the consumer path, using only binding calls.
3. Propose an optional `LoadBalancer` object for sites that want NICo to manage the bindings.
4. Propose an optional `NatGateway` that gives a VPC's hosts without bindings one shared egress address.

### 1.2 Definitions

- **VIP.** A public IP, from the public IP design, with listener bindings.
- **Listener.** A protocol, TCP or UDP, and port on the VIP and the backend port it goes to. `TCP 443 to 8443` sends VIP port 443 to port 8443 on the backend.
- **Backend.** An instance with a listener binding of the VIP. Its DPU translates for it, checks it and announces the VIP for it.
- **Health check.** A TCP connect or HTTP request the backend's DPU sends to its own backend, on an interval, with thresholds and a hold-down.
- **Edge pair.** Two hosts the operator sets aside for shared NAT gateways. NICo never allocates them to tenants.

### 1.3 Scope

In scope for v1: internet-facing IPv4 VIPs with TCP and UDP listeners, backends in the VIP's VPC, and TCP and HTTP health checks. Two parts are proposed as optional, and either can be dropped without changing the rest: the `LoadBalancer` object (open question 1) and the shared NAT gateway (open question 2).

Out of scope for v1: internal VIPs (host BGP anycast), SCTP listeners, a health check over UDP (open question 3), TLS termination and anything above layer 4, session affinity, backends in other VPCs, and IPv6.

#### 1.3.1 Assumptions, Constraints, Dependencies

- The public IP design: pools, `PublicIp`, `PublicIpBinding`, the internet link, the EVPN exclusion and the reuse invariant.
- HBN one-to-one translation with port rewrite, offloaded to hardware. HBN does not undo a destination translation from connection state, so each listener needs an explicit reply rule. When the backend also has an egress binding, HBN's port translation puts the link in dynamic mode, and whether listener flows then take connection-tracking entries is check V4 of the public IP design.
- For the optional NAT gateway only: the interconnect design's `edge_import_vnis` field and its observation, which take the gateway's route target to the VPC's DPUs. HBN's translation is not VRF-aware, so the VPCs whose gateways share an edge pair need prefixes that don't overlap (section 3.9).
- The leaf's internet VRF does ECMP across tray ports with enough paths for the largest backend set, and has resilient hashing configured at commissioning (section 3.4).

## 2. System Architecture

### 2.1 Where Each Edge Service Lives

The same figure appears in all three edge-service designs for [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988). This document covers the load-balancer listeners on the backends' DPUs and the optional edge pair.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    hosts["Tenant hosts<br/>bastion-1, db-1, web-1 to web-3"]
    dpu["Each host's own DPU<br/>public IPs, egress, load-balancer listeners<br/>(public IP design and this document)"]
    edge["Edge pair, optional<br/>shared NAT gateway, with its own<br/>leaf link (this document)"]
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
    class dpu,edge focus
```

### 2.2 Why Host BGP Anycast Is Not Enough

Host BGP anycast can serve internet clients today. The routing profile allows a public range, each instance interface can narrow what it may announce, and community 65100:02 moves the route from EVPN to the underlay. The DPU drops a dead host's routes when the tenant session's 9-second hold time runs out. What it does not cover:

- **Backends with private addresses.** Every backend holds the public VIP on its own interface and runs a BGP speaker. With no translation, a backend cannot serve the internet and keep only a private address.
- **Health from outside the host.** The tenant's own speaker decides when a backend serves. A backend whose application has failed while its speaker still runs keeps attracting traffic until the tenant's software or a consumer notices. Nothing on the provider side checks the application.
- **Public addresses tied to one tenant.** The allowed range belongs to the routing profile, so any VPC on that profile can announce any address in it (public IP design, section 5). Without 65100:02 the route also stays in the VPC's EVPN routes and reaches peered VPCs.

The listener binding keeps the distributed shape of anycast and moves each piece onto the DPU. The DPU translates, so the backend keeps a private address and needs no BGP speaker. The DPU checks the backend from outside the host and withdraws the VIP itself. The VIP is reserved by one tenant, announced only by the DPUs Core picked, and stays out of EVPN. A consumer cannot build this through NICo's API, because translation and announcements on the uplink are HBN configuration that only NICo sets.

### 2.3 A Load Balancer Is Bindings

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    client(("Client<br/>198.51.100.7")) --> border["Border pair"]
    border --> leaf["Leaf internet VRF<br/>203.0.113.40/32 via 2 paths, ECMP"]
    subgraph w1["web-1"]
        d1["DPU: listener binding<br/>check passing<br/>VIP announced"]
        h1["10.20.1.11"]
    end
    subgraph w2["web-2"]
        d2["DPU: listener binding<br/>check passing<br/>VIP announced"]
        h2["10.20.1.12"]
    end
    subgraph w3["web-3"]
        d3["DPU: listener binding<br/>check failing<br/>VIP withdrawn, no route"]
        h3["10.20.1.13, down"]
    end
    leaf --> d1 --> h1
    leaf --> d2 --> h2
    leaf -.-x d3
    d3 --> h3
```

The VIP `203.0.113.40` has a listener binding on each of web-1, web-2 and web-3. Each DPU installs the translation for its own backend, checks it, and announces the VIP /32 only while the check passes. The leaf has one route per announcing DPU and spreads flows across them. When web-3's check fails, its DPU withdraws the route and the leaf stops sending it new flows. No component outside the three DPUs and the leaf takes part.

### 2.4 Who Owns What

```mermaid
flowchart TB
    subgraph consumer["Consumer, optional"]
        ctl["Service controller<br/>picks backends, scales, names in DNS"]
    end
    subgraph nico["NICo"]
        lb["LoadBalancer object, optional<br/>manages bindings for a backend list"]
        bind["Listener bindings<br/>one per backend, whileHealthy"]
    end
    subgraph dpus["Each backend's DPU"]
        rules["Listener and reply rules"]
        check["Health check"]
        ann["VIP announcement"]
    end
    ctl -->|"creates and deletes bindings"| bind
    lb -->|"or creates and deletes bindings"| bind
    bind --> rules
    bind --> check
    check -->|"passing"| ann
```

NICo owns the bindings and everything the DPU does for them. Choosing backends, scaling them and naming the service belong to whoever creates the bindings: a consumer controller, a tenant by hand, or the optional `LoadBalancer` object.

## 3. Detailed Design

### Part A: Load Balancing

### 3.1 The Listener Binding

One backend's binding, in the running example:

```http
POST /v2/org/acme/nico/public-ip-binding
{
  "publicIpId": "6b2f8e14-93c0-4a57-8d1e-2f4c7a9b0e65",
  "instanceId": "8a2c6e10-7b4d-4f9e-b1a5-3c0d9e7f2b64",
  "listeners": {
    "privateAddress": "10.20.1.12",
    "ports": [
      { "protocol": "TCP", "port": 443, "targetPort": 8443 },
      { "protocol": "TCP", "port": 80,  "targetPort": 8080 }
    ]
  },
  "healthCheck": {
    "protocol": "HTTP", "port": 8080, "path": "/healthz",
    "intervalSeconds": 5, "timeoutSeconds": 5,
    "healthyThreshold": 3, "unhealthyThreshold": 2, "holdDownSeconds": 30
  }
}
```

A `healthCheck` makes the binding `whileHealthy`. Without one, the DPU announces the VIP for as long as the binding exists. The check has its own protocol and port, so a binding with UDP listeners is checked over TCP or HTTP on a port the backend serves for that purpose. Every listener binding of one public IP must carry the same ports, so a client hashed to any backend finds the same listeners. Core refuses a binding whose ports differ from the others. Within one binding, each protocol and port appears once, and so does each protocol and target port, because two inbound rules or two reply rules would match the same packets. Core also refuses a listener whose private address, protocol and target port are already the target of another public IP's listener, because the two reply rules would match the same packets. Up to eight listeners per binding.

### 3.2 Translation on Each Backend's DPU

Each listener becomes two rules on the backend's internet link. On web-2's DPU:

| Direction | Match | Rewrite to |
|---|---|---|
| In | destination 203.0.113.40, TCP 443 | 10.20.1.12, port 8443 |
| In | destination 203.0.113.40, TCP 80 | 10.20.1.12, port 8080 |
| Out | source 10.20.1.12, TCP source port 8443 | 203.0.113.40, port 443 |
| Out | source 10.20.1.12, TCP source port 8080 | 203.0.113.40, port 80 |

The reply rules exist because HBN does not undo a destination translation from connection state: a reply from 8443 would otherwise leave untranslated. They match on the backend's port, so the backend's own outbound connections from other ports are not rewritten to the VIP. Those use the host's egress binding, if it has one. Reply rules are one-to-one rules, which HBN evaluates before the egress binding's port translation.

Rendered through NVUE, next to the host's other bindings on the same link:

```yaml
acl:
  pubip_in_2024501:
    rule:
      '20':
        match: { ip: { dest-ip: 203.0.113.40/32, protocol: tcp, dest-port: { '443': {} } } }
        action: { dest-nat: { translate-ip: { 10.20.1.12: {} }, translate-port: { '8443': {} } } }
  pubip_out_2024501:
    rule:
      '20':
        match: { ip: { source-ip: 10.20.1.12/32, protocol: tcp, source-port: { '8443': {} } } }
        action: { source-nat: { translate-ip: { 203.0.113.40: {} }, translate-port: { '443': {} } } }
```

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
    D->>D: rewrite to 10.20.1.12:8443,<br/>security group check
    D->>B: SYN to<br/>10.20.1.12:8443
    B->>D: SYN-ACK from<br/>10.20.1.12:8443
    D->>D: rewrite source<br/>to 203.0.113.40:443
    D->>L: SYN-ACK from<br/>203.0.113.40:443
    L->>C: SYN-ACK
```

Every packet of a flow goes through the same DPU in both directions, so the path is symmetric by construction. A flow needs no state from any other DPU.

A UDP listener renders the same two rules with `protocol: udp`. The rules keep no connection state for either protocol, so a UDP listener costs the same as a TCP one. A datagram larger than the path MTU arrives as fragments, and only the first fragment carries the UDP ports. The later fragments miss the listener rule and the datagram is lost, so a service behind a UDP listener must keep its datagrams within the path MTU. QUIC and DNS already do.

### 3.3 Health Checks and Announcement

The agent runs each check from the DPU, inside HBN's network namespace and bound to the VPC's VRF, because the agent's own namespace has no route into a tenant VRF. Today the agent reaches HBN through `crictl exec` or the NVUE REST API, and neither is meant to run a probe inside a tenant VRF every few seconds per backend, so the probe mechanism is part of check V3. The check comes from the DPU's gateway address on the backend's interface, so the backend's security group must allow it. Core shows that source address in the binding's status.

```mermaid
stateDiagram-v2
    [*] --> Unknown: binding rendered
    Unknown --> Healthy: healthyThreshold passes
    Unknown --> Unhealthy: unhealthyThreshold failures
    Healthy --> Unhealthy: unhealthyThreshold failures
    Unhealthy --> HoldDown: healthyThreshold passes
    HoldDown --> Healthy: holdDownSeconds elapse, still passing
    HoldDown --> Unhealthy: any failure
    note right of Healthy: VIP announced
    note right of Unhealthy: VIP withdrawn
```

The VIP is announced with a `network` statement in the VPC's VRF, like any binding. The agent adds it when the backend becomes `Healthy` and removes it when it becomes `Unhealthy`, and BGP withdraws the route. Either change re-renders and applies the DPU's NVUE configuration, as any change does, and an apply can take more than 10 seconds.

A recovered backend waits through the hold-down before it is announced again, so a backend whose check flaps does not keep moving flows. A server that loses power needs no check: its DPU's leaf sessions drop, BFD notices within about a second, and the leaf removes its routes. A host OS that hangs while its DPU keeps running is caught only by the check. An `always` binding on that host stays announced.

With the defaults, a backend that stops answering is withdrawn after two failed checks, 10 to 15 seconds depending on where the failure falls against the 5-second interval and timeout, plus one NVUE apply and one BGP update. Check V4 measures it.

A consumer could get part of this by deleting a failed backend's binding (section 3.5). That path goes through the consumer, Core and the DPU's next config, and it stops when any of them is unavailable. The check on the backend's own DPU needs none of them. It runs next to the backend, outside the tenant's host, and acts on that backend's announcement only. It is the part of a load balancer that only the DPU can do.

### 3.4 The Leaf and Flow Stability

Which backend gets a flow is decided by the leaf's ECMP hash over the paths to the VIP. When a backend leaves the set, plain ECMP rehashes and can move flows of healthy backends too. Resilient hashing keeps every flow of the remaining backends where it was and moves only the flows of the backend that left. When a backend joins or recovers, some flows of the others move to it and reset, with either kind of hashing. More hash buckets shrink that share.

UDP has no connection to reset. When ECMP moves a UDP flow, its datagrams reach another backend with no signal to either end. A service that keeps per-client state over UDP has to tolerate that or carry its own session identifier.

With backends behind several leaves, the border picks a leaf first, so each leaf gets an equal share of flows whatever its number of backends. An even spread needs backends placed evenly across leaves or a border that weights paths, for example by BGP link bandwidth, and the border needs resilient hashing as much as the leaf.

On Cumulus Linux, resilient hashing is a switch-wide setting, and changing it restarts switchd. It therefore belongs in leaf commissioning, before any tenant traffic, and the design lists it as a site prerequisite. The leaf's strict reverse-path filtering, from the public IP design, has to accept replies from any of the VIP's paths (check V6).

### 3.5 Building a Load Balancer as a Consumer

A consumer needs four calls, all from the public IP design. For a Kubernetes cluster on acme's instances, a service controller handling a `LoadBalancer` service would:

1. Reserve the VIP: `POST /public-ip` in the cluster's VPC.
2. For each node with a ready endpoint, `POST /public-ip-binding` with the service's ports as listeners, the node port as target port, and a health check against it.
3. As endpoints move, create bindings on new nodes and delete bindings on nodes that lose their last endpoint.
4. Read each binding's `healthy` and `announced` to report the service's state, and publish the VIP in the service's status.

```mermaid
%%{init: {"sequence": {"actorMargin": 30, "width": 130}}}%%
sequenceDiagram
    participant K as Service<br/>controller
    participant N as NICo
    participant D as Backend DPUs
    participant L as Leaf
    K->>N: reserve public IP<br/>in VPC prod
    N-->>K: 203.0.113.40
    loop each node with a ready endpoint
        K->>N: listener binding,<br/>whileHealthy
        N->>D: binding in the<br/>DPU's network config
        D->>D: rules installed,<br/>health check passing
        D->>L: announce<br/>203.0.113.40/32
        D->>N: binding Ready,<br/>healthy, announced
    end
    K->>N: list bindings<br/>of 203.0.113.40
    N-->>K: 3 Ready, 2 announced
```

NICo does not know this is a load balancer. It sees bindings, checks them, renders them and reports them. The consumer owns the service.

### 3.6 The Optional LoadBalancer Object

For tenants without a consumer, NICo can manage the bindings itself (open question 1):

```http
POST /v2/org/acme/nico/load-balancer
{
  "name": "web",
  "vpcId": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
  "listeners": [
    { "protocol": "TCP", "port": 443, "targetPort": 8443 },
    { "protocol": "TCP", "port": 80,  "targetPort": 8080 }
  ],
  "backends": [
    { "instanceId": "5d3e9a17-2b6c-4f80-9e14-8c7a0b2f6d51", "privateAddress": "10.20.1.11" },
    { "instanceId": "8a2c6e10-7b4d-4f9e-b1a5-3c0d9e7f2b64", "privateAddress": "10.20.1.12" },
    { "instanceId": "c51b3f97-2e8a-4d6c-9f04-7a1e5b8d3c29", "privateAddress": "10.20.1.13" }
  ],
  "healthCheck": { "protocol": "HTTP", "port": 8080, "path": "/healthz" }
}
```

Core reserves the VIP, fills in the health-check defaults (5-second interval and timeout, 3 passes, 2 failures, 30-second hold-down), and keeps one binding per backend, marked as managed by the load balancer so it cannot be changed directly. Changing the backend list adds and removes bindings. Deleting the load balancer deletes its bindings and returns the VIP to the pool under the reuse invariant.

```json
{
  "id": "1d7e4a90-6c2b-4e85-a3f1-9b0c5d8e7f42",
  "name": "web",
  "address": "203.0.113.40",
  "state": "Ready",
  "healthCheckSource": "gateway address of each backend's interface",
  "backends": [
    { "privateAddress": "10.20.1.11", "binding": "Ready", "health": "Healthy", "announced": true },
    { "privateAddress": "10.20.1.12", "binding": "Ready", "health": "Healthy", "announced": true },
    { "privateAddress": "10.20.1.13", "binding": "Ready", "health": "Unhealthy", "announced": false,
      "message": "HTTP 503 from 10.20.1.13:8080/healthz, 2/2 failures" }
  ]
}
```

The load balancer's state follows its bindings. It is `Ready` when every binding is `Ready`, and as in the public IP design, health doesn't change readiness. Health and announcement are shown per backend, so a load balancer with no healthy backend is `Ready` with nothing announced. The object adds no datapath and no rendering of its own. It is bookkeeping over bindings, and it can be added later, or never, without changing anything else in this design.

### 3.7 Constraints

- **No one-to-one binding on a backend address.** HBN installs a link's one-to-one rules, listener reply rules included, at one priority, so the order between a one-to-one rule and a reply rule for the same address is not kept, and a reply could leave as the one-to-one address. Core refuses a listener binding for a private address with a one-to-one binding, and the reverse, until HBN keeps rule order (open question 4). Other addresses of the same instance can have one-to-one bindings, because their rules never match the same packets. Source translation on a backend is fine: it is evaluated after the one-to-one rules miss.
- **No two VIPs on one backend port.** Section 3.1.
- **Same ports on every binding of a VIP.** Section 3.1.
- **One VPC.** Every backend is in the VIP's VPC.
- **Internet links.** A backend needs an internet link for the VPC, which counts against its host's VLAN list like any binding.

### 3.8 Failure Behavior

| Event | Effect |
|---|---|
| Backend application stops answering | After `unhealthyThreshold` failed checks and one NVUE apply, the DPU withdraws the VIP. New flows go to the other backends. Flows to the failed backend were already failing. |
| Backend host or DPU powered off | Its leaf sessions drop and BFD withdraws its routes in about a second, with no health check involved. |
| Backend recovers | Announced again after the hold-down. With resilient hashing, only the flows hashed to its returning buckets move. |
| Every backend unhealthy | The VIP is withdrawn everywhere and clients have no route to it (open question 5). |
| Agent stops on a backend's DPU | HBN keeps the last announcement. The binding's health shows as stale in Core (open question 6). |
| One leaf of a backend fails | That backend keeps its path through the other leaf. |
| HBN restarted or replaced on a backend | That backend's traffic stops until the agent configures HBN again. Its sessions drop, so the leaf stops sending it flows. |

### Part B: Shared NAT Gateway (optional)

### 3.9 When to Use It

The public IP design gives each host its own egress address, which is the default. A shared gateway is for one case that the default cannot meet: a VPC's hosts leaving with one stable address, for example because a partner allow-lists it.

This is the one service in [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) that bindings alone cannot provide. One address cannot be translated on many hosts, because the replies would have to be steered by port. So it needs a place that holds the translation state for those hosts: a pair of hosts set aside as edges. Their DPUs do the work, with the same link and rules as any binding, so the edges are two ordinary hosts with no appliance software of their own. It is the one service in these designs with shared state, and the only one that fails over.

```http
POST /v2/org/acme/nico/nat-gateway
{ "name": "acme-egress", "vpcId": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10" }
```

Core refuses a gateway on a VPC that couldn't hold bindings (public IP design, section 3.3). It also refuses one when the VPC's prefixes overlap those of another VPC with a gateway on the same edge pair, and a new VPC prefix that would create such an overlap, because HBN's translation doesn't separate VRFs. A site with overlapping VPCs gives their gateways different edge pairs. Otherwise it reserves a public IP for the gateway from the public pool, visible to the tenant like any other, renders the gateway on both edges of an edge pair, and sets the VPC's `internetEgress` to `Gateway`. Hosts without a binding then get no egress binding and leave through the gateway. A host with any binding in the VPC has an internet link, and the link's default, at local preference 200, beats the gateway's default learned over EVPN. So Core gives that host's addresses without a one-to-one binding a source-translation binding from the egress pool, and the host leaves as its own addresses. The gateway serves the hosts without bindings. A tenant who allow-lists the gateway address gives hosts with bindings a `sourceTranslation` binding of a public IP it reserved, and adds that address to the list too.

### 3.10 On the Edges

```mermaid
flowchart TB
    subgraph vpc["VPC prod, hosts without a binding"]
        h["db-1 10.20.1.20"]
    end
    subgraph e1["Edge host 1, active"]
        g1["DPU: gateway VRF for prod<br/>port translation<br/>to 203.0.113.50"]
    end
    subgraph e2["Edge host 2, standby"]
        g2["DPU: same configuration<br/>routes prepended"]
    end
    leaf["Leaf internet VRF"]
    h -->|"0/0 over EVPN,<br/>edge 1 preferred"| g1
    h -.->|"used if<br/>edge 1 fails"| g2
    g1 -->|"announces<br/>203.0.113.50/32"| leaf
    g2 -.->|"announces 203.0.113.50/32,<br/>prepended"| leaf
```

Each edge DPU carries, per VPC with a gateway:

- A VRF joined to the VPC. It imports the VPC's native route target, so it learns the return routes to the VPC's instances.
- A default route exported under a gateway route target, `<datacenter_asn>:<gateway_vni>`, with the VNI from a `nat-gateway-vni` pool. Only the VPC imports it, through the interconnect design's `edge_import_vnis` field, and its DPUs report the import in the same observation. Exporting under the VPC's native route target would hand the default to every peered VPC too. Core refuses to start if this pool overlaps a VPC VNI pool or, where configured, the interconnect pool, and applies the interconnect design's check on literal route targets to it. It releases a gateway VNI the way the interconnect design releases an attachment VNI: only after both edges and every DPU of the VPC report the import gone.
- An internet link from the public IP design, with port translation onto the gateway address and an announcement of its /32.

This is the one place where an internet default enters a VPC's EVPN routes. The public IP design keeps the leaf's default out of EVPN so that no host's link ends up carrying another host's traffic. The gateway's default is meant to carry the VPC's traffic, it comes from the edges and not from a tenant host, and only this VPC imports its target, so peered VPCs never learn it.

Edge 1 is active. Edge 2 renders the same configuration and prepends its AS path on the default it exports into EVPN and on the /32 it announces to the leaf. The VPC's DPUs and the leaf both prefer edge 1, so outbound traffic and its replies meet the same connection table. The VPC's VRFs render `multipath aspath-ignore`, which governs ECMP, so check V7 confirms that the prepend still selects edge 1 on the VPC's DPUs. If edge 1 fails, its routes disappear in both directions and edge 2's take over. No controller is in that path. Core only picks which edge is active and changes it when an edge is replaced.

Flows reset on failover, because HBN has no NAT state synchronization between DPUs. A second address per edge, active/active, would avoid the reset but break the one property the gateway exists for, so it is not offered.

| Event | Effect |
|---|---|
| Active edge fails | Both directions move to the standby. Connections in flight reset. New connections work. |
| Standby edge fails | No effect on traffic. The gateway shows as degraded. |
| Both edges fail | Hosts without a binding lose the gateway's default and have no internet path until an edge returns. |

### 3.11 API Surface

- Load balancing uses the `PublicIp` and `PublicIpBinding` RPCs and REST resources from the public IP design. The public IP design reserves the binding's `listeners` kind and `health_check` field, and this design defines them:

```protobuf
message ListenerRules {
  string private_address = 1;
  repeated Listener listeners = 2;    // up to 8, identical on every binding of a public IP
}

message Listener {
  ListenerProtocol protocol = 1;      // TCP or UDP
  uint32 port = 2;
  uint32 target_port = 3;
}

message HealthCheck {
  HealthCheckProtocol protocol = 1;   // TCP or HTTP
  uint32 port = 2;
  string http_path = 3;
  uint32 interval_seconds = 4;        // default 5
  uint32 timeout_seconds = 5;         // default 5
  uint32 healthy_threshold = 6;       // default 3
  uint32 unhealthy_threshold = 7;     // default 2
  uint32 hold_down_seconds = 8;       // default 30
}
```

- Optional `LoadBalancer`: `CreateLoadBalancer`, `FindLoadBalancerIds`, `FindLoadBalancersByIds`, `UpdateLoadBalancer`, `DeleteLoadBalancer`, with RBAC entries for `ForgeAdminCLI` and `SiteAgent`, and `/v2/org/{org}/nico/load-balancer` for tenant admins.
- Optional `NatGateway`: the same five RPCs and `/v2/org/{org}/nico/nat-gateway`, and the `GATEWAY` value of the VPC's `internet_egress`. Edge designation is a provider-admin setting on a host, `SetEdgePair`, with a matching admin-cli command.

### 3.12 Validation on Hardware

Each check must pass on a DPU before the milestone that introduces the behavior merges:

- **V1.** Listener and reply rules with port rewrite, both directions, installed in hardware, for TCP and for UDP. No connection state is created for either.
- **V2.** A one-to-one rule and a reply rule on the same link: confirm the ordering problem behind the constraint in section 3.7, and confirm that reply rules match before the egress binding's port translation.
- **V3.** The health check from HBN's namespace in the VPC's VRF reaches the backend from the interface's gateway address.
- **V4.** Withdrawal after a backend failure and re-announcement after the hold-down, timed at the leaf.
- **V5.** ECMP spread across three or more backends, and the share of flows moved when a backend leaves or joins, with resilient hashing on.
- **V6.** Strict reverse-path filtering on the leaf accepts replies from every path of the VIP.
- **V7.** Shared NAT gateway: the AS-path prepend selects the active edge on the VPC's DPUs with the FNN VRF's multipath settings, and failing the active edge moves both directions together. New flows work, and flows in flight reset.

### 3.13 Compatibility and Migration

Listener bindings and health checks are additions to the binding from the public IP design, and older agents leave such bindings `Pending`. The `LoadBalancer` and `NatGateway` objects are new tables and RPCs, and the edge designation has no effect until used. Nothing existing changes.

### 3.14 Implementation Milestones

Each step is its own pull request, touches at most two of the review domains in `AGENTS.md`, and leaves the tree working on a site with no public pools.

1. This document.
2. Core: the `listeners` binding kind, its validation and the network config fields.
3. Agent: listener and reply rules. Checks V1, V2.
4. Agent and Core: `whileHealthy` health checks, announcement and withdrawal, health in the binding's status. Checks V3, V4, V5, V6.
5. The optional `LoadBalancer` object, then its REST.
6. Edge designation and the optional `NatGateway`, split the same way, after the interconnect design's milestones 6 and 7. Check V7.

## 4. Technical Considerations

### 4.1 Security

- **A failing or hostile backend keeps attracting traffic.** The DPU announces the VIP and the host does not. Core refuses a public pool that overlaps any routing profile's allowed anycast prefixes, the site's anycast prefixes or a VPC override's (public IP design, section 3.1), so no host can announce a VIP. A host that hangs while its DPU runs fails its check and is withdrawn, when the binding has a `healthCheck`. Without one, the VIP stays announced until the binding is removed (section 3.1).
- **A tenant adds another tenant's instance as a backend.** Core checks the organization of the public IP and the instance on every binding.
- **The health check as a probe.** It targets only the bound private address and port, from a fixed source the tenant can see and allow.
- **A flood against a VIP.** It is spread across the announcing backends. If check V4 of the public IP design shows that listener flows take connection-tracking entries, a flood can fill that backend DPU's hardware table, and HBN forwards the flows beyond it in software. The connection-tracking budget in the public IP design covers that case.
- **Edge hosts.** Never allocated to tenants. A gateway VRF on an edge learns only its VPC's routes, under route targets NICo allocates.

### 4.2 Observability

Per binding: health, last check result and latency, and whether the VIP is announced. Per VIP: backends announced against bindings `Ready`. Per NAT gateway: the active edge, translated sessions in use, failovers. Metrics: time from health failure to withdrawal, flaps suppressed by hold-down.

### 4.3 Scale

- Backends per VIP are bounded by the leaf's ECMP width for one prefix, and leaves per VIP by the border's.
- A listener binding adds a few rules to one DPU and nothing anywhere else, so capacity grows with the backends.
- A NAT gateway's throughput and sessions are those of one DPU. Each gateway needs an internet link on each edge uplink, so an edge pair carries as many gateways as the site's link VLAN list has entries, four in the public IP design's example, and their VPCs' prefixes can't overlap (section 3.9). Sites that want more give edge ports a longer list.

### 4.4 Acceptance Criteria

1. A consumer creates a public IP and listener bindings on three instances, and clients reach the service through the VIP with new connections spread across all three.
2. A backend whose health check fails stops getting new connections, and connections to the others continue.
3. A recovered backend is announced again after the hold-down.
4. Powering off a backend's host withdraws its route without a health check.
5. A listener binding on an instance with a one-to-one binding, or the reverse, is refused.
6. The optional `LoadBalancer` object produces the same bindings, and therefore the same behavior, as the consumer path.
7. With a NAT gateway, hosts without a binding leave as the gateway address, and hosts with a binding leave from their own addresses. Failing the active edge moves traffic to the standby.
8. Sites without public pools behave as before, and existing FNN tests pass unchanged.
9. A UDP listener delivers datagrams to a backend, and the replies leave from the VIP and the listener port.

## 5. Alternatives Considered

**A consumer load balancer on host BGP anycast.** The right answer for internal VIPs, and it stays. It also serves internet clients when every backend holds the public address and runs a BGP speaker, with the route moved to the underlay by community 65100:02. Section 2.2 lists what it does not cover: backends with private addresses, health checked from outside the host, and public addresses tied to one tenant.

**Central load-balancer appliances.** Every flow hairpins through a shared component that has to be sized, made redundant and kept in sync, while each backend's DPU already sits in its path.

**A load-balancer datapath separate from bindings.** More freedom to tune, but a second set of rules for the same DPU resources, and conflicts between the two would be found on hardware instead of at the API.

**Direct server return.** Replies skip translation, but the backend must hold the VIP on its own interface, which is host configuration NICo does not own.

**Connection tracking in place of reply rules.** Fewer rules, but HBN does not undo a destination translation from connection state.

**A NAT gateway active/active with an address per edge.** No reset on failover, but the VPC would leave with two addresses, which defeats the allow-listing case.

## 6. Relationship to Other Work

- **[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).** The tracking issue. This document covers its load-balancer and NAT-gateway items.
- **VPC public IPs and internet egress.** Defines the binding primitive, the internet link and the reuse invariant this design builds on.
- **VPC interconnect.** Load balancing doesn't depend on it. The optional NAT gateway uses its `edge_import_vnis` field and observation for the gateway's route target, and releases gateway VNIs by its rule. Where both are configured, the gateway VNI pool must not overlap the interconnect pool (section 3.10).
- **BGP peering from hosts.** Unchanged, and still the way to build internal VIPs.
- **Network security groups.** Applied after translation, unchanged.

## 7. Open Questions

1. **`LoadBalancer` object.** Should NICo carry the optional object, or stop at bindings and leave load-balancer products to consumers?
2. **Shared NAT gateway.** In NICo at all, now that each host has its own egress address?
3. **Health check over UDP.** A binding with UDP listeners is checked over TCP or HTTP in v1. Should NICo add a check over UDP, and what counts as a pass for a protocol with no handshake?
4. **Rule order.** If HBN later keeps the order of one-to-one rules, the constraint in section 3.7 can be lifted. Is refusing the right interim?
5. **No healthy backend.** Withdraw the VIP, as proposed, or announce it from every backend so clients reach something?
6. **Agent stops on a backend's DPU.** HBN keeps the last announcement. Is that acceptable, or should the announcement be tied to something that expires without the agent?
7. **Edge designation.** A host-level setting, a label, or a rack role? And how are edges replaced?
8. **Health-check source.** Should Core add an allow rule for it to the backend's security group?
