# VPC Service Endpoints

## Software Design Document

Revision history: 0.1 (2026-12-17), first draft.

Statements about current behavior describe `main` at commit `836080a9b77a04cf38c7f81323833c8dfce6a244`.

Requirement: none filed yet. This design adds to the VPC edge services tracked in [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).

## Summary

- A tenant or the operator publishes a **service** that lives in one VPC. Another VPC gets an **endpoint** for it and reaches the service on one private address, with no peering and no route between the two VPCs. This is the model of AWS PrivateLink.
- The provider side is the load-balancer design, pointed at a private address: a service address from an operator pool, with a listener binding on each backend's DPU, announced only while that backend's health check passes.
- The consumer side is one rule pair per instance interface on the consumer's own DPU. It rewrites the instance's private address to a site-unique source address, so the provider always sees an address it can answer. The DPU installs a route to a service address only for a VPC with an accepted endpoint.
- Both sides meet in a `services` VRF on the leaf, over a VLAN sub-interface of the DPU uplinks built like the public IP design's internet link. The leaf is configured once per port.
- No rule in the path keeps connection state. Consumer and provider prefixes can overlap, two consumers can use the same prefix, and two VPCs with the same prefix can sit on one DPU.
- In v1 the endpoint's address is the service's address, the same in every consumer VPC. An address from the consumer's own prefix needs one more translation, and section 3.12 says what that takes.

## 1. Introduction

Two VPCs can exchange traffic today in two ways. VPC peering imports each VPC's native route target into the other, so every instance on one side can route to every instance on the other, and network security groups are the only limit. The shared-service pattern in `docs/manuals/vpc/tenant_connectivity.md` gives a service VRF its own route target, which authorized VPCs import through their routing profile, and the service VRF imports the tenants' export targets for the return path.

Both put the two sides' addresses in one routing table. Peering between tenants is created by a provider admin, and the REST API has no invitation or acceptance exchange. The shared-service guide states the limit of the route-target pattern itself: it needs tenant return addresses that don't overlap in the service's routing table, and NICo's route-target imports and peering perform no source or destination translation. NICo also lets VPCs reuse a prefix where the site sets `tenant_prefix_overlap_enabled` and the routing profile is eligible, so overlapping tenants are a supported case that neither mechanism can serve.

What is missing is a way to expose one service, on listed ports, to chosen consumers, whatever addresses either side uses. That needs translation, and for a bare-metal host only the DPU in front of it can translate outside the tenant's control. The public IP design made that argument for internet traffic. This design applies the same primitives between VPCs.

The first consumers to keep in mind are services the operator runs for every tenant at a site: object storage, a container registry, a managed Kubernetes API. Tenant-to-tenant services use the same objects.

### 1.1 Purpose

1. A `VpcEndpointService` object: a service address, listeners, backends and a health check in the provider's VPC, and the organizations that may connect.
2. A `VpcEndpoint` object: one consumer VPC's connection to one service, with an acceptance step between the two owners.
3. The DPU datapath for both sides, built from rules the public IP and load-balancer designs already define.
4. The service link and the leaf's `services` VRF.
5. Readiness, revocation and address reuse from what the DPUs report.

Everything is additive. A site with no service pools and no service link VLANs sees no change.

### 1.2 Definitions

- **Service.** A set of listeners on one service address, served by backends in the provider's VPC or by a system the operator runs outside NICo.
- **Service address.** One private IPv4 address from an operator pool. It is unique at the site and is the address consumers connect to.
- **Endpoint.** One VPC's accepted connection to one service. It gives the VPC's instances a route to the service address and nothing else.
- **Source address.** One address from a second operator pool, assigned to one instance interface of a consumer VPC. The consumer's DPU rewrites the interface's private address to it on the way to a service.
- **Service link.** A VLAN sub-interface of a DPU uplink, in the VPC's VRF, with an eBGP session to the leaf's `services` VRF. It is built like the public IP design's internet link.
- **Services VRF.** A VRF on each tray-facing leaf that holds the service links of its tray ports. The network team extends it across the fabric like any tenant-independent VRF.

### 1.3 Scope

In scope for v1: IPv4, TCP and UDP listeners, consumer and provider VPCs that are FNN VPCs on hosts with a DPU in DPU mode, services whose backends are instances, services the operator announces from outside NICo, allow lists and acceptance, and security groups on both sides.

Out of scope for v1:

- An endpoint address from the consumer's own prefix (section 3.12).
- Reaching an endpoint from a peered VPC, from an interconnect attachment, or from a service in a service-VPC slot.
- Consumers on hosts without a DPU in DPU mode: Flat VPCs, zero-DPU hosts, BF4 Astra, and the External VPCs proposed in [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840).
- IPv6, SCTP, anything above layer 4, and ICMP to a service address.
- The DNS mechanism, which the VPC DNS design defines. Section 3.11 says how an endpoint uses it.

#### 1.3.1 Assumptions, Constraints, Dependencies

- The public IP design: the link construction, the link plan, the one-to-one rule pair, the EVPN exclusion, the observation contract and the reuse invariant. Service links need the HBN uplink marking that [#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796) added.
- The load-balancer design: `Listener`, `HealthCheck`, listener and reply rules, health-conditional announcement and the leaf's ECMP behavior.
- HBN translation rules are not VRF-aware. Port address translation keeps its connections in one connection-tracking zone shared by every VRF on the DPU, so two VPCs with overlapping prefixes on one DPU collide there. This design uses no port address translation.
- One-to-one static translation in HBN is stateless and bound to the sub-interface it is configured on. Every consumer rule in this design is of that kind.
- Listener rules are stateless and match layer-4 ports. Only the first fragment of a datagram carries ports, so fragments after the first do not match.
- Each tray-facing leaf carries a short list of VLAN sub-interfaces on every tray port in the `services` VRF, with eBGP toward the DPU, configured once at commissioning. The network team routes the `services` VRF between leaves and keeps it apart from the internet VRF and from tenant VRFs.
- VPC prefixes cannot overlap the service pool, the source pool, the operator's external service prefixes or the service link plan (section 3.1).
- For names only: the owned records of the VPC DNS design (section 3.11). Endpoints work by address without it.

## 2. System Architecture

### 2.1 Where It Sits

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 250}}}%%
flowchart TB
    chost["Consumer instances<br/>VPC prod, tenant acme"]
    cdpu["Each consumer host's<br/>own DPU: source rules,<br/>route to accepted<br/>service addresses only"]
    leaf["Leaf services VRF<br/>same configuration<br/>on every tray port"]
    pdpu["Each backend's own DPU<br/>listener rules,<br/>health check, service<br/>address announced"]
    phost["Backends<br/>VPC registry, operator"]
    ext["Operator service<br/>outside NICo:<br/>object storage"]
    chost --> cdpu
    cdpu -->|"service link: VLAN<br/>sub-interface, eBGP"| leaf
    leaf -->|"service link"| pdpu
    pdpu --> phost
    leaf --> ext
    classDef focus stroke-width:3px
    class cdpu,pdpu focus
```

A flow crosses two DPUs and the leaf. Each DPU holds only the rules of its own host. No device is shared between tenants except the leaf, which routes on addresses that are unique at the site.

### 2.2 The Running Example

The sibling designs use one tenant, `acme`. This one adds the operator and a second tenant, and gives all three the same prefix on purpose:

- acme's VPC `prod`, prefix `10.20.0.0/16`, VNI 2024501. `bastion-1` has `10.20.1.5` and `db-1` has `10.20.1.20`.
- The operator's organization `site-ops` has VPC `registry`, prefix `10.20.0.0/16`, VNI 2024610. `reg-1` (`10.20.1.11`) and `reg-2` (`10.20.1.12`) serve a container registry on TCP 8443.
- Tenant `globex` has VPC `ml`, prefix `10.20.0.0/16`, VNI 2024720. `train-1` has `10.20.1.5`, the same address as acme's bastion-1.
- Service pool `100.80.0.0/16`, source pool `100.96.0.0/12`. The registry service gets service address `100.80.0.40`, with listener TCP 443 to 8443.
- bastion-1's interface gets source address `100.96.3.17`, db-1's gets `100.96.3.18`, and train-1's gets `100.96.7.2`.
- The site's object storage runs outside NICo. The operator publishes it at `100.81.0.10`, inside the external service prefix `100.81.0.0/24`.

### 2.3 What Each Routing Table Holds

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 250}}}%%
flowchart TB
    c["VRF prod on<br/>bastion-1's DPU:<br/>its own VPC routes,<br/>as today, plus<br/>100.80.0.40/32 via<br/>the service link"]
    s["Leaf services VRF:<br/>100.80.0.40/32 via<br/>reg-1 and reg-2,<br/>100.96.3.17/32 via bastion-1,<br/>100.96.7.2/32 via train-1,<br/>100.81.0.0/24 via the<br/>storage network"]
    p["VRF registry on<br/>reg-1's DPU:<br/>its own VPC routes,<br/>as today, plus<br/>100.96.0.0/12 via<br/>the service link"]
    c <-->|"eBGP on the<br/>service link"| s
    s <-->|"eBGP on the<br/>service link"| p
```

No table holds another VPC's prefix. `prod` learns one /32. `registry` learns the source pool's aggregate. The leaf holds service addresses and source addresses, all from operator pools. That is why overlap does not matter anywhere in the path.

### 2.4 Component Breakdown

Each part copies a pattern that exists or that a sibling design defines:

- **Objects.** `VpcEndpointService` and `VpcEndpoint` follow the network security group path: model in `api-model`, tables in `api-db`, RPCs in `forge.proto` with `internal_rbac_rules.rs` entries, admin-cli and `/v2` REST.
- **Allocation.** Service and source addresses come from IPv4 resource pools. Service links take a VLAN from a fixed list and a /31 from a link plan, as internet links do.
- **Provider rules.** Listener bindings from the load-balancer design, rendered on a service link.
- **Consumer rules.** The one-to-one rule pair from the public IP design, with a source address in place of a public IP.
- **Readiness and release.** A controller in the shape of `vpc_peering_controller`, which today keeps a deleting peering until every affected DPU has acknowledged its removal. The DPU's report follows the `service_vpc_network_observation` contract.

## 3. Detailed Design

### 3.1 Pools and Site Configuration

```toml
[pools.service-ipv4]
type = "ipv4"
prefix = "100.80.0.0/16"

[pools.service-source-ipv4]
type = "ipv4"
prefix = "100.96.0.0/12"

[fnn.service_links]
vlans = [3911, 3912]
link_plan = "/etc/nico/service-link-plan.toml"
external_service_prefixes = ["100.81.0.0/24"]
max_endpoints_per_vpc = 32
```

`service-ipv4` feeds service addresses. `service-source-ipv4` feeds source addresses, one per instance interface in a VPC with an endpoint. Neither pool hands out the first or the last address of its prefix. Every address is used as a /32 and those two would work, but hosts and middleboxes on the way treat them as network and broadcast addresses. Both are private space the operator sets aside, so the source pool can be sized for every interface at the site. `external_service_prefixes` lists the ranges in which the operator may publish services that NICo does not render (section 3.3). `vlans` and `link_plan` have the meaning they have in the public IP design, with their own VLAN list and their own blocks.

Core refuses to start if any of these four ranges overlap each other, a site prefix, an existing VPC prefix, the public IP design's pools and link plan, the interconnect design's link prefix, any routing profile's `allowed_anycast_prefixes` or the site's `anycast_site_prefixes`. It refuses a new VPC prefix, a tenant-managed site prefix and a VPC routing override's `allowed_anycast_prefixes` that overlap them. This design adds them to the remote-prefix check in the interconnect design's vetting. A service address has to mean the same thing in every VPC, and a source address must never be an address a tenant could hold.

The service link needs no restriction on routing profiles. The internet link brings a default route, which is why the public IP design limits it to profiles without one. The service link brings only /32s from operator pools.

### 3.2 Publishing a Service

The registry, published by the operator from its own VPC:

```http
POST /v2/org/site-ops/nico/vpc-endpoint-service
{
  "name": "registry",
  "vpcId": "c7a1e0b4-3d52-4f8a-9b6e-1f0d2a4c8e73",
  "listeners": [ { "protocol": "TCP", "port": 443, "targetPort": 8443 } ],
  "backends": [
    { "instanceId": "2e9b4c61-7a0d-4f35-8c12-5d6e7f809a1b", "privateAddress": "10.20.1.11" },
    { "instanceId": "91d3f7a2-0b6c-4e48-a5d9-3c2b1a0f9e8d", "privateAddress": "10.20.1.12" }
  ],
  "healthCheck": { "protocol": "HTTP", "port": 8443, "path": "/healthz" },
  "access": { "allowedOrganizations": ["acme", "globex"], "acceptance": "Manual" },
  "dnsName": "registry.site-ops.example."
}
```

Core reserves a service address from `service-ipv4` and keeps one listener binding per backend, marked as managed by the service. The binding is the load-balancer design's listener binding with two differences: its address is the service address, and it is rendered on the backend's service link, so the address is announced to the `services` VRF and never to the internet VRF.

`access` says who may connect. `allowedOrganizations` lists tenant organizations, and `allOrganizations: true` opens the service to every tenant at the site, which is what an operator service usually wants. `acceptance` is `Automatic` or `Manual`.

`dnsName` is optional, and only a provider admin can set it (section 3.11).

A tenant publishes a service the same way from its own organization. Core checks that the VPC and every backend instance belong to the caller's organization, as the binding checks do in the public IP design.

### 3.3 Three Kinds of Service

A service names its backends in one of three ways.

- **`backends`.** A list of instances and private addresses in the service's VPC, with the service's listeners and health check. Core manages the listener bindings. This is the load-balancer design's optional `LoadBalancer` object with a private address, and it does not depend on that object being adopted.
- **`loadBalancerId`.** If the `LoadBalancer` object is adopted, a service can point at one in the same VPC. The service takes its listeners, backends and health check from the load balancer, and Core keeps a second listener binding per backend on the service link. One health check per backend drives both announcements. The backends then serve internet clients on the public VIP and consumers on the service address.
- **`external`.** Provider admins only. The service has no VPC and no backends in NICo. The operator gives an address inside `external_service_prefixes` and the listeners, and the site's own network announces that address into the `services` VRF and routes the source pool back. NICo renders only the consumer side. This covers storage and other systems that do not run on NICo instances.

The `external` kind is also how a service is published from a VPC with no DPU. An External VPC under [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) is realized on switches by a provider, so NICo has no place to render a listener there. The provider admin publishes the service as `external`, and whoever runs that fabric announces the address into the `services` VRF. Flat VPCs are the same case.

### 3.4 Endpoints and Acceptance

acme asks for an endpoint in `prod`:

```http
POST /v2/org/acme/nico/vpc-endpoint
{
  "name": "registry",
  "vpcId": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
  "serviceId": "5f0c9d3e-8a47-4b12-b6f1-0e2d4c6a8b90"
}
```

A tenant finds services through `GET /vpc-endpoint-service?available=true`, which lists the services whose allow list includes the caller's organization. Each entry shows the id, name, DNS name, listeners and owning organization, and nothing about the provider's VPC, backends or other consumers. A request for a service that does not list the caller's organization is answered as if the service did not exist.

The REST API has no acceptance exchange between tenants today, so this one is new:

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant A as acme<br/>(consumer)
    participant N as NICo Core
    participant O as site-ops<br/>(provider)
    participant D as DPUs of prod
    A->>N: create endpoint<br/>for service registry
    N->>N: acme on the allow list,<br/>VPC prod eligible
    N-->>A: PendingAcceptance
    O->>N: list connections<br/>of registry
    N-->>O: acme, PendingAcceptance
    O->>N: accept
    N->>N: source addresses for prod's<br/>interfaces, hosts advanced
    N-->>A: Pending
    D->>N: fetch config
    D->>N: rules installed,<br/>route accepted
    N-->>A: Ready, address<br/>100.80.0.40
```

With `acceptance: Automatic`, Core accepts as soon as the allow list matches. The provider sees each connection as the consumer's organization, the endpoint's id and its state. It can reject a pending connection and revoke an accepted one at any time.

Core refuses an endpoint when:

1. The service does not list the caller's organization, or the VPC belongs to another organization.
2. The VPC is not an FNN VPC, or any host that carries it has no DPU in DPU mode.
3. The VPC already has an endpoint for the service or an endpoint with the same name, or has `max_endpoints_per_vpc` endpoints.
4. A DPU that carries the VPC has no free VLAN in `fnn.service_links.vlans`.
5. The source pool cannot cover the VPC's instance interfaces.

An endpoint belongs to the whole VPC. Every instance in it can reach the service, subject to its security group, and an instance created later gets its source address and rules with the rest of its network config. While a VPC has endpoints, Core refuses to allocate an instance in it on a DPU with no free service VLAN, and refuses the allocation with `RESOURCE_EXHAUSTED` if the source pool is empty.

```mermaid
stateDiagram-v2
    [*] --> PendingAcceptance: created
    PendingAcceptance --> Pending: accepted
    PendingAcceptance --> Rejected: rejected
    Pending --> Ready: all DPUs report it
    Pending --> Error: HBN refused the rules
    Ready --> Pending: newer config
    Error --> Pending: config changed
    Ready --> Revoking: revoked
    Pending --> Revoking
    Revoking --> Rejected: no DPU reports it
    Ready --> Deleting: deleted
    Rejected --> Deleting: deleted
    Deleting --> [*]: no DPU reports it
```

An endpoint is created as `PendingAcceptance` once the allow list matches. It moves to `Pending` when the provider accepts it, or at once when acceptance is `Automatic`. It is `Ready` when every DPU of the VPC reports the endpoint for its current config, and goes back to `Pending` while a newer config is not yet applied. A provider's revocation and a consumer's deletion both wait until no DPU reports the endpoint. The consumer can delete an endpoint in any state, and the figure draws that only from `Ready` and `Rejected`.

A service is `Ready` when every listener binding it manages is `Ready`. As in the load-balancer design, health does not change readiness: a service with no healthy backend is `Ready` and announced nowhere. An `external` service is `Ready` once stored, and NICo does not observe its far side.

### 3.5 The Service Link

For each VPC with an endpoint, or with a backend of a service, a DPU gets one sub-interface per uplink in the VPC's VRF, with a /31 from the service link plan and an eBGP session to that uplink's leaf. The construction, the plan file, the use of LLDP to find the leaf port and the "lowest free VLAN" rule are those of the public IP design's internet link. The two link types use separate VLAN lists and separate sub-interfaces. One-to-one rules are bound to their sub-interface, so a host's public IP rules and its service rules should never see each other's packets (check V3).

A VPC can both publish services and have endpoints. On a DPU that has a backend of that VPC, the VPC takes two service links, one for each role, and two VLANs from the list. A backend's reply rule and a source rule for the same private address would otherwise sit on one sub-interface at one priority, which is the ordering problem the load-balancer design describes for one-to-one bindings on a backend address. On separate sub-interfaces the two never meet, and routing picks the link: source addresses are reached through the provider link, service addresses through the consumer link (check V7).

The leaf side, configured at commissioning and identical in shape on every tray port:

```text
interface swp12.3911
 vrf services
 ip address 100.126.12.44/31
!
ip route 100.96.0.0/12 blackhole vrf services
ip prefix-list SVC-FROM-TRAYS seq 10 permit 100.80.0.0/16 ge 32
ip prefix-list SVC-FROM-TRAYS seq 20 permit 100.96.0.0/12 ge 32
ip prefix-list SVC-TO-TRAYS seq 10 permit 100.80.0.0/16 ge 32
ip prefix-list SVC-TO-TRAYS seq 20 permit 100.81.0.0/24 le 32
ip prefix-list SVC-TO-TRAYS seq 30 permit 100.96.0.0/12
!
router bgp 65100 vrf services
 neighbor SVC-TRAYS peer-group
 neighbor SVC-TRAYS remote-as external
 neighbor SVC-TRAYS ttl-security hops 1
 neighbor SVC-TRAYS password <bgp_leaf_session_password>
 neighbor SVC-TRAYS bfd
 neighbor 100.126.12.45 peer-group SVC-TRAYS
 address-family ipv4 unicast
  network 100.96.0.0/12
  neighbor SVC-TRAYS prefix-list SVC-FROM-TRAYS in
  neighbor SVC-TRAYS prefix-list SVC-TO-TRAYS out
 exit-address-family
```

The leaf accepts only /32s from the two pools. It sends trays every service /32 it knows and the source pool's aggregate. Each DPU then filters what it installs (sections 3.6 and 3.7), so the leaf needs no per-tenant configuration. Tray sub-interfaces in the `services` VRF run strict reverse-path filtering, as in the internet VRF.

The VPC's export to EVPN excludes the service link prefixes, the DPU's source and service /32s and every route learned on a service link, with the export route map the public IP design adds for internet links. If a learned service /32 reached EVPN, every VPC peered with the consumer would reach the service through the consumer's DPU. An endpoint is not transitive, and the exclusion is what keeps it so.

### 3.6 The Consumer's DPU

On bastion-1's DPU, for VPC `prod`:

```yaml
interface:
  p0_if.3911:
    type: sub
    base-interface: p0_if
    vlan: 3911
    ip:
      address:
        100.126.12.45/31: {}
      vrf: prod
    acl:
      svcsrc_in_2024501: { inbound: {} }
      svcsrc_out_2024501: { outbound: {} }
acl:
  svcsrc_in_2024501:
    type: ipv4
    rule:
      '10':
        match: { ip: { dest-ip: 100.96.3.17/32 } }
        action: { dest-nat: { translate-ip: { 10.20.1.5: {} } } }
  svcsrc_out_2024501:
    type: ipv4
    rule:
      '10':
        match: { ip: { source-ip: 10.20.1.5/32 } }
        action: { source-nat: { translate-ip: { 100.96.3.17: {} } } }
```

This is the one-to-one rule pair of the public IP design with a source address where the public IP was. There is one pair per instance interface of the VPC behind this DPU, whatever the number of endpoints. In the VPC's BGP instance on the DPU:

- Each leaf session on the service link accepts exactly the service /32s of the VPC's accepted endpoints. The filter is a prefix list the agent renders from the network config. A VPC with no endpoint for a service never installs a route to it, and nothing a host does can change that.
- For each accepted service address the VRF also holds a blackhole static at the administrative distance FNN already uses for the site's null routes. When every backend is unhealthy and the /32 is withdrawn, traffic to the service address is dropped on the DPU. Without the static it would follow whatever less specific route the VPC has, such as a profile's default (check V4).
- The DPU announces the source addresses of its own interfaces, each with a `network` statement backed by a blackhole static, as the public IP design announces a public /32. It announces nothing else on a consumer link.
- A DPU can hold a consumer link and a provider link at once, when one host has interfaces in both VPCs or backs a service its own VPC consumes. The service /32 the DPU announces on the provider link then comes back from the leaf on the consumer link with the DPU's own AS in the path, and BGP drops it as a loop. The consumer sessions therefore accept one occurrence of the DPU's own AS. The prefix list still limits what they accept to the accepted service /32s, so nothing else the DPU announces can return this way (check V11).
- The link drops inbound packets whose source is not an accepted service address on one of its listener ports. Whether that is a filter rule ahead of the translation or a source match in the translation rule is check V5.

Only the interface's own address gets a source address. An address a host announces through host BGP has no rule, so its packets leave the link with a private source and the leaf's reverse-path filter drops them.

### 3.7 The Provider's DPU

On reg-2's DPU, for VPC `registry`, the service link carries the load-balancer design's listener and reply rules:

```yaml
acl:
  svc_in_2024610:
    rule:
      '20':
        match: { ip: { dest-ip: 100.80.0.40/32, protocol: tcp, dest-port: { '443': {} } } }
        action: { dest-nat: { translate-ip: { 10.20.1.12: {} }, translate-port: { '8443': {} } } }
  svc_out_2024610:
    rule:
      '20':
        match: { ip: { source-ip: 10.20.1.12/32, protocol: tcp, source-port: { '8443': {} } } }
        action: { source-nat: { translate-ip: { 100.80.0.40: {} }, translate-port: { '443': {} } } }
```

The health check, its state machine, the hold-down and the announcement of the service /32 only while the backend is `Healthy` are sections 3.3 and 3.4 of the load-balancer design, unchanged. The leaf spreads consumers across the backends that announce the address. On the provider link the DPU accepts only the source pool's aggregate from the leaf, so a backend can answer any consumer and can route to nothing else in the `services` VRF.

A backend replies to a source address, and the reply has to leave on the interface the request arrived on. A host with one interface does this by itself. A host with interfaces in several VPCs needs a route for the source pool through the interface that backs the service, or its replies follow the default route into another VPC and are lost. NICo does not configure routes on the host, so the service's documentation states the source pool and the health check does not cover this: the check comes from the DPU, and the host answers it on the right interface either way.

The backend sees each consumer as its source address. That address is stable for the life of the consumer's interface, so the provider can log it and write security group rules against the source pool. The load-balancer design refuses a second VIP on a backend port because two reply rules on one link would match the same packets. A service listener sits on another sub-interface, so the same backend port can serve a public VIP and a service address (check V6).

### 3.8 A Connection End to End

```mermaid
%%{init: {"sequence": {"actorMargin": 10, "width": 105}}}%%
sequenceDiagram
    participant C as bastion-1<br/>10.20.1.5
    participant CD as bastion-1's<br/>DPU
    participant L as Leaf<br/>services VRF
    participant PD as reg-2's<br/>DPU
    participant B as reg-2<br/>10.20.1.12
    C->>CD: SYN to<br/>100.80.0.40:443
    CD->>CD: security group,<br/>route via link,<br/>source to<br/>100.96.3.17
    CD->>L: from 100.96.3.17<br/>to 100.80.0.40:443
    L->>PD: ECMP picks<br/>reg-2's link
    PD->>PD: rewrite to<br/>10.20.1.12:8443,<br/>security group
    PD->>B: from 100.96.3.17<br/>to 10.20.1.12:8443
    B->>PD: SYN-ACK to<br/>100.96.3.17
    PD->>L: from<br/>100.80.0.40:443<br/>to 100.96.3.17
    L->>CD: only this DPU<br/>announces<br/>100.96.3.17
    CD->>C: from<br/>100.80.0.40:443<br/>to 10.20.1.5
```

globex's train-1 has the same private address as bastion-1 and connects at the same moment from the same source port. Its DPU rewrites the source to `100.96.7.2`, so the leaf and the backend see two different flows. The backend's own address, `10.20.1.12`, also exists in `prod` and in `ml`, and no consumer ever sees it.

### 3.9 Overlapping Prefixes

Overlap is harmless here for two reasons. Outside each VPC's own VRF, a packet carries only a service address and a source address, both from operator pools. And no rule in the path keeps connection state, so the shared connection-tracking zone that makes port translation collide across VRFs is never used (checks V1 and V2).

- **Consumer and provider use the same prefix.** Works. Neither VRF holds a route of the other (section 2.3).
- **Two consumers use the same prefix.** Works. Each interface has its own source address.
- **Two VPCs with the same prefix on one DPU.** Works. Each VPC's rules are on its own sub-interface, and one-to-one rules are bound to the sub-interface. The public IP design refuses bindings in overlapping VPCs on one DPU because its source-translation bindings translate ports. Endpoints need no such refusal, and the overlapping-prefix design (`designs/networking/vpc-nat-overlapping-prefixes.md`, section 3.7) places these rules in the stateless rows of its matrix. Check V2 covers a DPU that also has port translation active on an internet link. It asks on a service link what that design's check N1 asks on an internet link.
- **The limit.** No VPC prefix can overlap the service pool, the source pool, the external service prefixes or the service link plan (section 3.1). The operator picks ranges tenants are unlikely to want.

### 3.10 Security Groups

Security groups filter at the instance's interface, on the same DPU as the translation and on the private side of it. Nothing about them changes, and neither side's group opens anything by itself.

- **Consumer.** An egress rule to the service address and listener port. With stateless rules the consumer also permits the return traffic from the service address. With `stateful_egress`, where the site enables it, the return is permitted automatically.
- **Provider.** An ingress rule from the source pool to the backend's target port, and one for the health check, which comes from the DPU's gateway address on the backend's interface as in the load-balancer design.

The endpoint decides whether a route exists, and the security group decides which of the VPC's instances may use it. Core does not edit either group. Open question 5 asks whether it should require one.

A provider that needs to tell consumers apart at layer 3 cannot do it from the source pool alone. Open question 4 asks whether a connection should show the provider its source addresses.

### 3.11 DNS

Names come from the VPC DNS design (`designs/networking/vpc-dns.md`), through its owned records (section 3.4 there). This design adds no DNS mechanism of its own. `VpcEndpoint` is an owner kind there and reserves the label `svc`.

- **The endpoint's name.** In the transaction that accepts an endpoint, Core calls `put_owned` for the consumer VPC with the endpoint as owner. It writes an A record at `<endpoint name>.svc.<zone>` whose value is the endpoint's address. With the private zone `corp.internal` on `prod`, acme's endpoint `registry` is `registry.svc.corp.internal` and answers `100.80.0.40`. Core keeps endpoint names unique per VPC, which the owner contract requires. The endpoint reports the FQDN next to its address.
- **Removal.** Core calls `delete_owned` in the transaction that revokes or deletes the endpoint. A resolver can keep answering for one poll interval plus the record's TTL, as for any record. During that time the name points at an address the VPC no longer has a route to.
- **Other VPCs.** The record exists only in the consumer VPC's zone, and only that VPC's resolvers hold it. A VPC without an endpoint has no record for the service.
- **No zone.** In a consumer VPC without a private zone, `put_owned` writes nothing. The endpoint reports no name, and the consumer uses the address.
- **Reverse.** An endpoint asks for no PTR. The service address is outside the VPC's prefixes.
- **Readiness.** The name does not gate `Ready`. The endpoint's status carries the zone serial of the write, and the VPC's `atSerial` count shows when every resolver has it.

The record is written at acceptance, before the endpoint is `Ready`. Until the DPUs install the route, the name resolves to an address with no route yet, which is what a consumer that uses the address directly sees too.

The name under `svc` differs between consumer VPCs, because each VPC has its own zone. A provider that wants one name in every consumer VPC, for example to present one certificate, needs an absolute name. The VPC DNS design allows an owner kind to publish one into a VPC's overlay and leaves it to the owner kind to decide which names it may publish. This design decides as follows. A service can carry a `dnsName`, an absolute name, and only a provider admin can set it, so the operator answers for every such name. For each accepted endpoint of that service, Core also publishes `dnsName` with the endpoint's address into the consumer VPC's overlay, with the endpoint as owner, and removes it with the endpoint. A service a tenant publishes gets the names under `svc` only (open question 10).

### 3.12 Endpoint Addresses from the Consumer's Own Prefix

In v1 the endpoint's address is the service address. A consumer might want an address from its own VPC prefix instead: its own choice of address, and one that its peers and attachments could route to.

That takes one more translation, between the local address and the service address. It has to happen before the packet leaves the consumer's routing domain, because a local address is not unique anywhere else. On the consumer's DPU that means translating the destination of a packet leaving the service link and the source of the reply entering it. Every rule in this design and in the sibling designs does the opposite: destinations are translated on packets entering a link, and sources on packets leaving it. This design does not assume HBN accepts a rule in the other direction, or two translations of one packet on one sub-interface.

Two ways to add local addresses later, neither in v1:

- **On the consumer's DPU**, if HBN supports it: one more stateless rule per endpoint and listener on the consumer link. Nothing else in this design changes, and the endpoint gains an optional `localAddress`.
- **On an edge pair.** The leaf's `services` VRF sends destinations it does not know to the load-balancer design's edge pair. The consumer's DPU has already made the source unique, so the edge can match on the consumer VPC's source addresses and the local address, translate the destination on the way in and the source of the reply on the way out, and send the packet back to the leaf. The rules are stateless, so both edges can be active. The cost is a detour through the edge for every flow of every local endpoint, and source addresses allocated in per-VPC blocks so that the edge's match stays short.

Open question 1 asks which, if either, is wanted.

### 3.13 Network Config and Status

Core adds the DPU's service links to its network config. Field numbers are the next free ones after those the sibling designs propose.

```protobuf
message ManagedHostNetworkConfigResponse {
  // ...existing fields...
  repeated ServiceLinkConfig service_links = 125;
}

message ServiceLinkConfig {
  common.UUID internal_uuid = 1;      // stable per DPU, uplink, VPC and role
  common.VpcId vpc_id = 2;
  uint32 vpc_vni = 3;
  string uplink = 4;                  // "p0_if" or "p1_if"
  uint32 vlan_id = 5;                 // from fnn.service_links.vlans
  string link_prefix = 6;             // IPv4 /31 from the service link plan
  oneof role {
    ServiceConsumerConfig consumer = 7;
    ServiceProviderConfig provider = 8;
  }
}

message ServiceConsumerConfig {
  repeated ServiceSourceRule sources = 1;        // private_address, source_address
  repeated ServiceEndpointConfig endpoints = 2;  // endpoint_id, service_address, listeners
}

message ServiceProviderConfig {
  string source_pool = 1;                        // the only prefix accepted from the leaf
  repeated InternetBindingConfig bindings = 2;   // listener bindings, public IP design
}
```

The provider role reuses `InternetBindingConfig` with its `listeners` kind and `health_check`, so the agent renders a service listener with the code that renders a load-balancer listener. The agent reports what HBN did as a complete replacement of its previous report and names the network config version it describes, as `service_vpc_network_observation` does today:

```protobuf
message DpuNetworkStatus {
  // ...existing fields...
  // 21 and 22 are proposed by the sibling designs.
  optional ServiceLinkStatusObservation service_link_observation = 23;
}

message ServiceLinkStatusObservation {
  repeated ServiceLinkObservation links = 1;
  optional string network_config_version = 2;    // the config this describes
}

message ServiceLinkObservation {
  common.UUID internal_uuid = 1;
  string bgp_state = 2;
  repeated common.UUID endpoints_installed = 3;  // consumer role: route filter and source rules in place
  repeated string source_addresses_announced = 4;
  repeated InternetBindingObservation bindings = 5;  // provider role
  string message = 6;
}
```

Older agents leave the observation unset, so endpoints on their VPCs stay `Pending` and the status names the DPU.

### 3.14 Readiness, Revocation and Address Reuse

Accepting an endpoint advances the network config version of every host that carries the VPC, in the same transaction, with `try_update_network_config`, as VPC peering deletion does today. The endpoint controller then waits until each of those hosts reports a service link observation for its current config version with the endpoint in `endpoints_installed`. It reads the hosts again on every pass, so a host that joins the VPC in the meantime is waited for too. The endpoint shows `dpus: { expected, applied }` like an interconnect attachment. Leaf sessions are shown per link and do not gate `Ready`.

Revocation and deletion run the same way in reverse. Core removes the endpoint from the hosts' config and keeps it in `Revoking` or `Deleting` until no DPU reports it. A provider that revokes a consumer can therefore see when the last DPU has dropped the route. A DPU that does not report holds the endpoint in that state, and the status names it.

Addresses follow the public IP design's invariant. A source address is never rendered on a DPU while another DPU still reports it, and goes back to the pool only when the DPU that announced it reports it gone. A service address goes back to the pool only when no backend's DPU reports a binding of it and no consumer's DPU reports an endpoint for it. A service cannot be deleted while it has endpoints that are not `Rejected`. Deleting it first revokes them. Termination needs no new gate: the isolated network config a released host must report has no service links. A force-deleted host is handled as in the public IP design, and its addresses are held until its DPU is reimaged or reports again.

The instance status gains a `services` part with its own `configs_synced`, per the per-integration rule in `docs/architecture/networking_integrations.md`: the instance's source address per VPC, the endpoints installed for it, and its links.

### 3.15 Failure Behavior

| Event | Effect |
|---|---|
| A backend stops answering | Its DPU withdraws the service /32 after the health check's failure threshold. New flows go to the other backends. |
| Every backend unhealthy | The service /32 is withdrawn everywhere. Consumers' DPUs drop traffic to it on the blackhole static. Endpoints stay `Ready`. |
| Backend host or DPU powered off | Its leaf sessions drop and BFD withdraws its routes in about a second. |
| One leaf session of a consumer's DPU drops | That leaf withdraws the host's source /32s and the DPU loses that path to the service. Traffic continues on the other uplink. |
| Both leaf sessions of a consumer's DPU drop | That host cannot reach any service. Its endpoints stay `Ready` and its links show the sessions down. Other hosts are unaffected. |
| A backend joins or leaves | Some flows move to another backend and reset, as in the load-balancer design. The leaf's resilient hashing limits which. |
| Provider revokes an endpoint | Consumers' DPUs remove the route on their next config. The endpoint is `Rejected` once all of them report. |
| Agent stops on a DPU | HBN keeps the last configuration. Reports go stale, and Core shows the endpoints or bindings on that DPU as stale. |
| Core unavailable | No change to any datapath. New endpoints, acceptances and revocations wait. |
| Source pool empty | Accepting an endpoint, or allocating an instance in a VPC with endpoints, is refused with `RESOURCE_EXHAUSTED`. |

Nothing in the path fails over, because nothing in the path holds state for more than one host.

### 3.16 API Surface

```protobuf
message VpcEndpointService {
  common.UUID id = 1;
  string tenant_organization_id = 2;
  optional common.VpcId vpc_id = 3;        // unset for an external service
  string address = 4;                      // from service-ipv4, or operator-supplied for external
  repeated Listener listeners = 5;         // load-balancer design
  oneof source {
    ServiceBackends backends = 6;          // instance_id and private_address per backend
    common.UUID load_balancer_id = 7;
    ExternalService external = 8;
  }
  optional HealthCheck health_check = 9;   // load-balancer design
  ServiceAccess access = 10;               // allowed organizations or all, acceptance mode
  optional string dns_name = 11;           // absolute name, provider admins only
  Metadata metadata = 12;
  string version = 13;
  VpcEndpointServiceStatus status = 14;    // state, per-backend binding, health, announced
}

message VpcEndpoint {
  common.UUID id = 1;
  string tenant_organization_id = 2;
  common.VpcId vpc_id = 3;
  common.UUID service_id = 4;
  Metadata metadata = 5;
  string version = 6;
  VpcEndpointStatus status = 7;            // state, address, listeners, DNS names, DPUs expected and applied
}
```

- RPCs: `CreateVpcEndpointService`, `FindVpcEndpointServiceIds`, `FindVpcEndpointServicesByIds`, `UpdateVpcEndpointService`, `DeleteVpcEndpointService`, the same five for `VpcEndpoint`, and `AcceptVpcEndpoint` and `RejectVpcEndpoint`, which also revokes. Each gets an `internal_rbac_rules.rs` entry for `ForgeAdminCLI` and `SiteAgent`, like the network security group RPCs.
- After creation a service's listeners are fixed. Backends, health check, access and metadata can change. Narrowing the allow list does not revoke accepted endpoints, which the provider revokes one by one.
- REST: `/v2/org/{org}/nico/vpc-endpoint-service` and `/v2/org/{org}/nico/vpc-endpoint` for tenant admins, and `/v2/org/{org}/nico/vpc-endpoint-service/{id}/connection` with `accept` and `reject` for the service's owner. The `external` kind is for provider admins.
- admin-cli: `vpc-endpoint-service create|show|update|delete|connections` and `vpc-endpoint create|show|accept|reject|delete`.

The allow list and the acceptance state live in Core, because they decide what a DPU renders. REST scopes each call to the caller's organization, as it does for peering today.

### 3.17 Validation on Hardware

Each check belongs to the milestone that introduces the behavior and must pass on DPUs before that milestone merges. V1 and V2 run with hand-written NVUE before milestone 2. If either fails, the design stops there.

- **V1.** A one-to-one rule pair on a service link in a tenant VRF translates both directions in hardware and creates no connection state.
- **V2.** Two VPCs with the same prefix on one DPU, each with a service link, send from the same private address and port to the same service address at the same time, and the two flows stay apart. Repeated with a source-translation binding active on an internet link of the same DPU.
- **V3.** A service link and an internet link in one VRF: an address with a one-to-one public binding and a source address is translated by the rules of the link its packet leaves on, and by no others.
- **V4.** The consumer link installs only the accepted service /32s. When a /32 is withdrawn, traffic to it is dropped on the DPU and does not follow the VPC's default.
- **V5.** The consumer link drops inbound packets from any source that is not an accepted service address and listener port. The check fixes the mechanism.
- **V6.** Listener and reply rules on a service link, on a backend port that also serves a public VIP on an internet link.
- **V7.** A VPC with both roles on one DPU: replies to consumers and the VPC's own connections to another service each leave on the right link with the right source.
- **V8.** No other DPU, in the VPC or in a peered VPC, learns a service link prefix, a source /32 or a service /32. A VRF without a service link renders byte for byte as before.
- **V9.** Strict reverse-path filtering in the `services` VRF drops a spoofed source address and accepts replies from every path of a service address.
- **V10.** A released source address or service address is never announced by two DPUs.
- **V11.** A DPU with a provider link and a consumer link for the same service: the consumer VRF installs the service /32 it learns back from the leaf, and a host behind that DPU reaches the service through the leaf.

### 3.18 Compatibility and Migration

Migrations add the service, endpoint and service link tables. The pools and `fnn.service_links` are optional configuration. The network config and status fields are optional and ignored by older agents, whose endpoints stay `Pending`. Nothing existing changes, and a VRF without a service link renders as before.

A site that serves tenants through a shared-service route target today can keep it. Moving a service to endpoints means publishing it as `external` at an address inside `external_service_prefixes`, and removing the route target from the profiles once tenants have moved.

### 3.19 Implementation Milestones

Each step is its own pull request, touches at most two of the review domains in `AGENTS.md`, and leaves the tree working on a site with no service pools. Milestones 4 to 6 come after the public IP design's link and one-to-one milestones and the load-balancer design's listener and health-check milestones.

1. This document.
2. Schema: service, endpoint and service link tables.
3. Core: `VpcEndpointService` with the `external` kind, `VpcEndpoint`, allow list, acceptance, pools, RPCs, RBAC and admin-cli.
4. Core: service link allocation, source addresses and the network config fields for the consumer role.
5. Agent: the consumer link, its rules, route filter, blackhole statics, EVPN exclusion and the observation, with golden files under `crates/agent/templates/tests`. Checks V1 to V5, V8, V9.
6. Core: the endpoint controller, revocation, address release and the instance's `services` status. Check V10.
7. Core and agent: the `backends` kind on the provider role. Checks V6, V7, V11.
8. The `loadBalancerId` kind, if the `LoadBalancer` object is adopted.
9. REST for all of the above.

Milestones 3 to 6 give a usable feature by themselves: operator services published as `external`, reached from tenant VPCs through endpoints.

## 4. Technical Considerations

### 4.1 Security

The hosts on both sides are untrusted. Everything below is enforced on a DPU or on the leaf.

- **A VPC without an endpoint reaches a service.** Its DPUs have no service link, or have one whose route filter does not list the service address. The filter is DPU configuration that Core renders. A host cannot add the route through host BGP, because Core refuses pools that overlap any allowed anycast prefix.
- **A consumer reaches more than the service.** The consumer's VRF holds one /32 per endpoint. The backend's DPU translates only the listener ports, and anything else addressed to the service address matches no rule and is dropped.
- **A provider reaches into a consumer.** A backend's packets are translated only when they come from a listener's target port, and anything else leaves with a private source that the leaf drops. A packet from the target port to an arbitrary source address is delivered only if the VPC behind that address has an endpoint for the service (check V5), and is then subject to the consumer's security group like any reply.
- **A host spoofs another interface's source address.** A spoofed private source matches no rule and leaves untranslated. The leaf's strict reverse-path filter drops it, and it drops a forged source address for the same reason.
- **A peered VPC or a customer network rides along.** The EVPN exclusion keeps service routes on the host's own DPU, so they reach no peer and no interconnect attachment.
- **A tenant learns about services or tenants it should not see.** Listing shows only services whose allow list names the caller. The provider sees the consumer's organization and endpoint id, and the consumer sees the owning organization, and neither sees the other's VPC, prefixes or instances.
- **A revoked consumer keeps access.** The endpoint stays `Revoking` until every DPU reports the route gone, and the provider can see which DPU has not.
- **An address is reused too early.** Section 3.14.

### 4.2 Observability

Per endpoint: state, DPUs expected and applied, and the DPUs that have not reported. Per service: connections by state, and per backend the binding state, health and announcement. Per DPU: service links with BGP state, source addresses announced and endpoints installed. Per pool: free and used addresses. Metrics: endpoints not ready, by reason, time from acceptance to `Ready`, and time from revocation to the last DPU's report.

### 4.3 Scale

- **Leaf.** One more VLAN list per tray port. With two VLANs, a leaf with 32 tray ports configures 64 more neighbors with BFD, idle until a DPU has a link. The `services` VRF holds one /32 per service address path and one /32 per instance interface in a VPC with an endpoint. A site with 4,000 such interfaces carries 4,000 more /32s in that VRF.
- **Service links per host.** One per uplink for each VLAN in the list. A VPC that both publishes and consumes on one DPU uses two.
- **Consumer DPU.** Two rules per instance interface and one prefix-list entry per endpoint. Nothing grows with the number of services at the site or with the number of consumers of a service.
- **Provider DPU.** Two rules per listener, whatever the number of consumers.
- **Endpoints per VPC.** Capped by `max_endpoints_per_vpc`. Accepting or revoking one advances the network config of the VPC's hosts once, as a peering change does.
- **Backends per service.** Bounded by the leaf's ECMP width for one prefix.
- **Throughput.** Both translations are stateless rewrites, so a flow is limited by the two DPUs and the fabric, and no connection table fills (check V1).

### 4.4 Acceptance Criteria

1. A provider publishes a service with two backends. A consumer on the allow list creates an endpoint, the provider accepts it, and instances in the consumer's VPC reach the service on its listener port once the endpoint is `Ready`.
2. The same works when the consumer's VPC, the provider's VPC and a second consumer's VPC all use one prefix, with identical private addresses in use at the same time.
3. An instance in a VPC without an endpoint cannot reach the service address. An instance in a VPC peered with the consumer cannot either.
4. A consumer cannot reach any other port or address of the provider's VPC, and a backend cannot reach an instance in a VPC that has no endpoint for its service.
5. A backend whose health check fails stops getting new connections. With no healthy backend, consumers' packets are dropped on their own DPUs.
6. Revoking an endpoint removes the route from every DPU of the consumer's VPC, and the endpoint reports `Rejected` only then.
7. An `external` service announced by the site's network is reached through an endpoint, and the service sees source addresses from the source pool.
8. A released source address is not announced by two DPUs.
9. Sites without service pools behave as before, and existing FNN tests pass unchanged.

## 5. Alternatives Considered

The three placements of the datapath, side by side:

| | Leak a /32 between VRFs | Translate on each side's own DPU (chosen) | Translate on an edge pair |
|---|---|---|---|
| Mechanism | The provider exports the service /32 under a service route target that consumers import. The provider imports the consumers' routes for the return path. Filters limit the rest. | Source rule on the consumer's DPU, listener rule on the backend's DPU, routed through the leaf's `services` VRF. | Each consumer VPC gets a gateway VRF on the edge, joined over EVPN. The edge translates source and destination. |
| Overlapping prefixes | Fail. The provider's VRF needs a route back to every consumer, so no two consumers can overlap and none can overlap the provider. | Work in every combination. | Work between a consumer and the provider. Port translation shares one connection-tracking zone, so the VPCs on an edge pair cannot overlap each other. |
| What the other side can route to | The provider holds routes to every instance of every consumer. Isolation rests on filters. | One /32 on the consumer side, the source pool on the provider side. | One /32 on the consumer side. |
| State and failure | None. | None. A failure touches one host. | Per flow, on the active edge. Flows reset on failover. |
| Path and capacity | Direct over EVPN, in hardware. | Through the leaf, in hardware. Grows with the hosts. | Every flow detours through one DPU. |
| Cost | Nothing new on the leaf. No pools. | A second VLAN list on tray ports, two operator pools, one source address per interface. | Edge hosts, and a VLAN on the edge per consumer VPC. |

**Route leaking.** It is the cheapest path and it exists today in two forms, peering and the shared-service route target. A per-service form would add the service target through the interconnect design's `edge_import_vnis` and tag the service /32 with `route_targets_on_exports_by_prefix`. It fails the requirement that made this design necessary: the provider's routing table must hold every consumer's addresses. It stays the right tool for services whose consumers never overlap and where the operator accepts isolation by filter.

**An edge pair doing both translations.** It is the load-balancer design's NAT gateway turned inward, and it reuses the gateway VRF, the gateway route target and the active/standby pair. It is the only one of the three that could serve a consumer with no DPU of its own, if that VPC's routes can reach the edge. It brings back what the sibling designs avoid: a shared device sized for the sum of every consumer's traffic, per-flow state that resets on failover, and the overlap limit of port translation. It also needs the edge to translate a destination on a packet leaving a link (section 3.12). Object storage is the first consumer, and its traffic should not converge on two DPUs.

**Port translation to one source address per DPU.** One address per DPU and VPC, as the public IP design's egress binding does, would save source addresses. It keeps state, and its connection-tracking zone is shared across VRFs, so overlapping VPCs on one DPU would collide. Source addresses are private space, and one per interface is cheap.

**Reuse the internet link and the internet VRF.** No second VLAN list. But the internet link's default route would carry any VPC with a link to any service address, the service would see the consumer's public egress address, and VPCs whose profile brings a default could have no endpoints at all.

**A service-VPC slot per consumer.** Service-VPC slots attach a workload that runs on the consumer's DPU to a VPC. A proxy in a slot could front a remote service, but it is a second datapath on every consumer DPU, slots are unavailable with `tenant_prefix_overlap_enabled`, and the proxy would still need a path to the provider that does not exist.

**Peering with security groups.** Available today. Both VPCs learn all of each other's routes, the prefixes cannot overlap, and peering between tenants needs a provider admin.

## 6. Relationship to Other Work

- **[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).** The tracking issue for VPC edge services. Service endpoints are one more of them.
- **VPC public IPs and internet egress.** Supplies the link construction, the one-to-one rule pair, the EVPN exclusion, the observation contract and the reuse invariant. A `PublicIp` is not used: service and source addresses come from their own pools and are announced to another leaf VRF.
- **VPC load balancing.** Supplies listeners, health checks and conditional announcement. A service can point at a `LoadBalancer` if that object is adopted. The NAT gateway is unrelated: a service /32 is more specific than any default, so a VPC can have both. The edge pair is used only by the alternatives above.
- **VPC interconnect.** Independent. Its vetting gains the service pools, and its `edge_import_vnis` field would carry the service target of the route-leaking alternative. An endpoint is not reachable from an attachment in v1.
- **[#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) (External VPC providers).** A proposal. An External VPC has no DPU, so it cannot hold an endpoint in v1, and a service that lives in one is published as `external` (section 3.3).
- **Service VPCs** (`designs/service-vpc`). A different problem: a client that runs on the DPU and attaches to a VPC through a slot. A slot's interface gets no source address in v1.
- **Shared-service route targets and VPC peering.** Unchanged, and still the way to connect VPCs that should share a routing table.
- **Network security groups.** Unchanged, applied on the private side of both translations.
- **VPC DNS** (`designs/networking/vpc-dns.md`). Supplies owned records, the reserved label and absolute names in the overlay. `VpcEndpoint` is one of its owner kinds, with the label `svc` (section 3.11).
- **NAT with overlapping prefixes** (`designs/networking/vpc-nat-overlapping-prefixes.md`). Its matrix places the rules of this design in the stateless rows, and none of its guard rails count service links. Check V2 here and its check N1 ask the same question.

## 7. Open Questions

1. **Local endpoint addresses.** v1 gives every consumer the service address. Is an address from the consumer's own prefix needed, and if so, can HBN translate a destination on a packet leaving an uplink sub-interface, or should the edge pair do it (section 3.12)?
2. **One link type or two.** The service link repeats the internet link in a second leaf VRF. Should the two share one network config message with a role, and one VLAN list that the operator splits between the VRFs?
3. **Where authorization lives.** The allow list and acceptance are in Core in this design. The Service VPC design leaves authorization to the layer above NICo. Which applies here?
4. **Consumer identity at the provider.** Should a connection show the provider the consumer's source addresses, so it can filter and account per consumer? That also tells the provider how many interfaces the consumer has.
5. **Security group requirement.** Should Core refuse an endpoint in a VPC whose instances have no effective security group, as the public IP design proposes for bindings?
6. **Endpoints for part of a VPC.** An endpoint covers every instance of its VPC. Is a selector for some instances worth its cost, given that security groups already narrow who can use it?
7. **Source address aggregation.** Source addresses are /32s in the `services` VRF. Should Core allocate them in blocks per leaf so the fabric carries aggregates?
8. **Consumers without a DPU.** Flat and External VPCs cannot hold an endpoint in v1. Should the [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) contract gain a capability for it, or is the edge pair the place?
9. **ICMP.** Listener rules match TCP and UDP ports, so ICMP errors addressed to a service address or sent by a backend are not translated. Is that acceptable for v1 when both links carry the same MTU?
10. **Absolute names for tenant services.** Only a provider admin can set a service's `dnsName` in v1 (section 3.11). Should a tenant-published service be able to carry one, and how would the tenant show that the name is its own?
