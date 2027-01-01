# VPC Service Endpoints

## Software Design Document

Statements about current behavior describe `main` at commit `836080a9b77a04cf38c7f81323833c8dfce6a244`.

Requirement: [#10737](https://github.com/dsx-ai-factory/infra-controller/issues/10737). This design adds to the VPC services tracked in [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).

## Summary

A tenant or the operator cannot offer one service in a VPC to other VPCs today without connecting the whole networks. VPC peering and shared-service route targets both put the two sides' addresses in one routing table, so the consumer can route to every instance of the provider and only security groups stand between them. Neither works when the two sides use the same prefix, and neither lets the service's owner choose who connects. An operator registry or a team's database therefore cannot be offered to tenants whose prefixes overlap, and every tenant it is offered to gets a route to the whole provider VPC.

- A tenant or the operator publishes a **service** that lives in one VPC. Another VPC gets an **endpoint** for it and reaches the service on one private address, with no peering and no route between the two VPCs. This is the model of AWS PrivateLink.
- The provider side is the load-balancer design, pointed at a private address: a service address from an operator pool, with listener rules on each backend's DPU, announced only while that backend's health check passes.
- The consumer side is a set of rules per instance interface on the consumer's own DPU. They rewrite the instance's private address to a site-unique source address, so the provider always sees an address it can answer. The DPU installs a route to a service address only for a VPC with an accepted endpoint, and translates only traffic to that service's listeners.
- Both sides meet in a `services` VRF on the leaf, over a VLAN sub-interface of a DPU uplink built like the public IP design's internet link.
- Every rule in the path is a static rule that translates a packet from its own headers, and each direction has its own rule. Consumer and provider prefixes can overlap, and two consumers can use the same prefix.
- The endpoint's address is the service's address, the same in every consumer VPC.

## 1. Introduction

Two VPCs can exchange traffic today in two ways. VPC peering imports each VPC's native route target into the other, so every instance on one side can route to every instance on the other, and network security groups are the only limit. Core refuses every peering unless the site sets `vpc_peering_policy` to `exclusive` or its deprecated alias `mixed`, which admit pairs of compatible virtualization types, and `vpc_peering_policy_on_existing = "none"` stops the imports of stored peerings. The shared-service pattern in `docs/manuals/vpc/tenant_connectivity.md` gives a service VRF its own route target, which authorized VPCs import through their routing profile, and the service VRF imports the tenants' export targets for the return path.

Both put the two sides' addresses in one routing table. Peering between tenants is created by a provider admin, and the REST API has no invitation or acceptance exchange. The shared-service guide states the limit of the route-target pattern itself: it needs tenant return addresses that don't overlap in the service's routing table, and NICo's route-target imports and peering perform no source or destination translation. NICo also lets VPCs reuse a prefix where the site sets `tenant_prefix_overlap_enabled` and the routing profile is eligible, so overlapping tenants are a supported case that neither mechanism can serve.

What is missing is a way to expose one service, on listed ports, to chosen consumers, whatever addresses either side uses. That needs translation, and for a bare-metal host only the DPU in front of it can translate outside the tenant's control. The public IP design made that argument for internet traffic. This design applies the same primitives between VPCs.

The first consumers to keep in mind are services the operator runs for every tenant at a site: a container registry, a managed Kubernetes API. Tenant-to-tenant services use the same objects.

### 1.1 Purpose

The design gives a service's owner an object to publish and each consumer an object to request, and connects the two through translation on each host's own DPU, so no VPC's prefix enters another VPC's routing table. It defines:

1. A `VpcEndpointService` object: a service address, listeners, backends and a health check in the provider's VPC, and the organizations that may connect.
2. A `VpcEndpoint` object: one consumer VPC's connection to one service, with an acceptance step between the two owners.
3. The DPU datapath for both sides, built from rules the public IP and load-balancer designs already define.
4. The service link and the leaf's `services` VRF.
5. One lifecycle for both objects, driven by what the DPUs report.

Everything is additive. A site without a `[service_links]` section sees no change, and Core refuses services and endpoints there.

### 1.2 Definitions

- **Service.** A set of listeners on one service address, served by backend instances in the provider's VPC.
- **Service address.** One private IPv4 address from an operator pool. It is unique at the site and is the address consumers connect to.
- **Endpoint.** One VPC's accepted connection to one service. It gives the VPC's instances a route to the service address and nothing else.
- **Source address.** One address from a second operator pool, assigned to one instance interface of a consumer VPC. The consumer's DPU rewrites the interface's private address to it on the way to a service.
- **Service link.** A VLAN sub-interface of a DPU uplink, in the VPC's VRF, with an eBGP session to the leaf's `services` VRF. It is built like the public IP design's internet link. A link has one role: consumer or provider.
- **Services VRF.** A VRF on each tray-facing leaf that holds the service links of its tray ports. The network team extends it across the fabric like any tenant-independent VRF.

### 1.3 Scope

In scope for v1: IPv4, TCP and UDP listeners, consumer and provider VPCs that are FNN VPCs on hosts with a DPU, services whose backends are instances, allow lists and acceptance, and security groups on both sides.

Out of scope for v1:

- An endpoint address from the consumer's own prefix.
- Reaching an endpoint from a peered VPC, from an interconnect attachment, or from a service in a service-VPC slot.
- Consumers on hosts without a DPU in DPU mode: Flat VPCs, zero-DPU hosts, BF4 Astra, and the External VPCs proposed in [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840).
- IPv6, SCTP, anything above layer 4, and ICMP to a service address.
- Names. Endpoints work by address.
- Storage networks. A storage service reachable on one address can be published from an operator VPC as an ordinary service, with endpoints in tenant VPCs. Per-tenant storage networks, a service on many addresses, and storage protocols that need a direct L2 or RDMA path each need a design of their own.

Section 7 lists what is designed for later.

#### 1.3.1 Assumptions, Constraints, Dependencies

- The public IP design: the link construction, the one-to-one rule pair, the EVPN exclusion and the DPU's report of what it applied. Service links need the HBN uplink marking that [#9796](https://github.com/dsx-ai-factory/infra-controller/pull/9796) added.
- The load-balancer design: `LoadBalancerListener`, `LoadBalancerHealthCheck`, listener and reply rules, health-conditional announcement and the leaf's ECMP behavior.
- HBN translation rules are not VRF-aware. Port address translation keeps its connections in one connection-tracking zone shared by every VRF on the DPU, so two VPCs with overlapping prefixes on one DPU collide there. This design uses no port address translation.
- A static translation rule in HBN is bound to the sub-interface it is configured on and translates each packet from its own headers. HBN does not reverse a translation from connection state, so each direction has its own rule. Every rule in this design is of that kind.
- Listener rules match layer-4 ports. Only the first fragment of a datagram carries ports, so fragments after the first do not match.
- Each tray-facing leaf carries the service link VLANs on every tray port in the `services` VRF, with eBGP toward the DPU. The network team routes the `services` VRF between leaves and keeps it apart from the internet VRF and from tenant VRFs.
- VPC prefixes cannot overlap the service pool, the source pool or the service link pool (section 3.1).

## 2. System Architecture

### 2.1 Where It Sits

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 250}}}%%
flowchart TB
    chost["Consumer instances<br/>VPC prod, tenant acme"]
    cdpu["Each consumer host's<br/>own DPU: source rules,<br/>route to accepted<br/>service addresses only"]
    leaf["Leaf services VRF"]
    pdpu["Each backend's own DPU<br/>listener rules,<br/>health check, service<br/>address announced"]
    phost["Backends<br/>VPC registry, operator"]
    chost --> cdpu
    cdpu -->|"service link: VLAN<br/>sub-interface, eBGP"| leaf
    leaf -->|"service link"| pdpu
    pdpu --> phost
    classDef focus stroke-width:3px
    class cdpu,pdpu focus
```

A flow crosses two DPUs and the leaf. Each DPU holds only the rules of its own host. No device is shared between tenants except the leaf, which routes on addresses that are unique at the site.

### 2.2 The Running Example

The running example of the other VPC service designs has one tenant, `acme`. Service endpoints add the operator and a second tenant, and all three get the same prefix on purpose:

- acme's VPC `prod`, prefix `10.20.0.0/16`, VNI 2024501. `bastion-1` has `10.20.1.5` and `db-1` has `10.20.1.20`.
- The operator's organization `site-ops` has VPC `registry`, prefix `10.20.0.0/16`, VNI 2024610. `reg-1` (`10.20.1.11`) and `reg-2` (`10.20.1.12`) serve a container registry on TCP 8443.
- Tenant `globex` has VPC `ml`, prefix `10.20.0.0/16`, VNI 2024720. `train-1` has `10.20.1.5`, the same address as acme's bastion-1.
- Service pool `100.80.0.0/16`, source pool `100.96.0.0/12`. The registry service gets service address `100.80.0.40`, with listener TCP 443 to 8443.
- bastion-1's interface gets source address `100.96.3.17`, db-1's gets `100.96.3.18`, and train-1's gets `100.96.7.2`.

The registry allows acme and globex, with manual acceptance (section 3.2). Creating it gives each backend's DPU a provider link: reg-2's is VLAN 2980 with `100.126.20.7/31`, the leaf holding `100.126.20.6`. acme asks for an endpoint in `prod`, globex for one in `ml`, and site-ops accepts both (section 3.4). Each acceptance gives every instance of the VPC a consumer link and its interfaces their source addresses: bastion-1's link is VLAN 2980 with `100.126.12.45/31`, the leaf holding `100.126.12.44`.

Core then sends bastion-1's DPU a `ServiceLink` with role `CONSUMER`, VNI 2024501, one `sources` entry from `10.20.1.5` to `100.96.3.17`, and one `endpoints` entry for `100.80.0.40` with TCP 443 (section 3.11). From it the DPU renders the rule pair of section 3.6, a route filter that admits only `100.80.0.40/32` from the leaf, and an announcement of `100.96.3.17/32`. reg-2's DPU gets a `ServiceLink` with role `PROVIDER`, VNI 2024610, `source_pool` `100.96.0.0/12`, and one `services` entry with `service_address` `100.80.0.40`, `backend_address` `10.20.1.12`, listener TCP 443 to 8443 and the HTTP check. It renders the listener and reply rules of section 3.7 and announces `100.80.0.40/32` while the check passes.

One connection from bastion-1, hop by hop, as section 3.8 draws it:

| Hop | Source | Destination |
|---|---|---|
| bastion-1 sends | `10.20.1.5:40000` | `100.80.0.40:443` |
| bastion-1's DPU to the leaf | `100.96.3.17:40000` | `100.80.0.40:443` |
| reg-2's DPU to reg-2 | `100.96.3.17:40000` | `10.20.1.12:8443` |
| reg-2 replies | `10.20.1.12:8443` | `100.96.3.17:40000` |
| reg-2's DPU to the leaf | `100.80.0.40:443` | `100.96.3.17:40000` |
| bastion-1's DPU to bastion-1 | `100.80.0.40:443` | `10.20.1.5:40000` |

### 2.3 What Each Routing Table Holds

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 250}}}%%
flowchart TB
    c["VRF prod on<br/>bastion-1's DPU:<br/>its own VPC routes,<br/>as today, plus<br/>100.80.0.40/32 via<br/>the service link"]
    s["Leaf services VRF:<br/>100.80.0.40/32 via<br/>reg-1 and reg-2,<br/>100.96.3.17/32 via bastion-1,<br/>100.96.7.2/32 via train-1"]
    p["VRF registry on<br/>reg-1's DPU:<br/>its own VPC routes,<br/>as today, plus<br/>100.96.0.0/12 via<br/>the service link"]
    c <-->|"eBGP on the<br/>service link"| s
    s <-->|"eBGP on the<br/>service link"| p
```

No table holds another VPC's prefix. `prod` learns one /32. `registry` learns the source pool's aggregate. The leaf holds service addresses and source addresses, all from operator pools. Overlap between VPCs therefore has no effect anywhere in the path.

### 2.4 Component Breakdown

Each part copies a pattern that exists or that a sibling design defines:

- **Objects.** `VpcEndpointService` and `VpcEndpoint` follow the network security group path: model in `api-model`, tables in `api-db`, RPCs in `forge.proto` with `internal_rbac_rules.rs` entries, and admin-cli.
- **Allocation.** Core picks the lowest free address of the service pool for a service and of the source pool for an interface. A service link takes the DPU's lowest free VLAN from a fixed list and the lowest free /31 of a link pool, as an internet link does.
- **Provider rules.** The load-balancer design's listener and reply rules, rendered on a provider service link.
- **Consumer rules.** The one-to-one rule pair from the public IP design, with a source address in place of a public IP, narrowed to the listeners of the VPC's accepted endpoints.
- **Lifecycle.** The controller pattern that serves public IPs, NAT gateways, load balancers and interconnect attachments also serves services and endpoints. A DPU reports the config version it applied and a state per object (section 3.12).

## 3. Detailed Design

### 3.1 Pools and Site Configuration

```toml
[service_links]
vlans = [2980, 2981]
link_pool = "100.126.0.0/16"
peer_asn = 65100
uplink = "p0_if"
service_pool = "100.80.0.0/16"
source_pool = "100.96.0.0/12"
max_endpoints_per_vpc = 32
```

`service_pool` feeds service addresses, one per service. `source_pool` feeds source addresses, one per instance interface in a VPC with an accepted endpoint. Neither pool hands out the first or the last address of its prefix. Every address is used as a /32 and those two would work, but hosts and middleboxes on the way treat them as network and broadcast addresses. Both are private space the operator sets aside, so the source pool can be sized for every interface at the site.

`vlans` lists the VLANs a DPU can use for service links. A DPU takes the lowest free one for each VPC and role, so the list length caps the links of one DPU. `link_pool` is carved into /31s, with the leaf on the even address and the DPU on the odd one. `peer_asn` is the ASN of the leaf's `services` VRF. `uplink` is the DPU uplink the links are built on, `p0_if` when left out. `max_endpoints_per_vpc` is 32 when left out.

Core refuses to start when:

- `vlans` is empty, holds a VLAN outside 1 to 4094 or holds one twice, `link_pool` holds no /31, or `peer_asn` or `max_endpoints_per_vpc` is 0.
- `max_endpoints_per_vpc` is above 481. Each ACL of a consumer link takes one rule per instance interface, endpoint and listener. A DPU carries at most 17 interfaces of one VPC, the physical function and 16 virtual functions, and a service has at most 8 listeners, so 481 endpoints is the most that fits the 65,535 rules of an ACL.
- The three ranges overlap each other.
- One of them overlaps the public IP pool, the internet link pool or egress pool, a GW slot's address, a site fabric prefix or one of the site's `anycast_site_prefixes`.
- A service VLAN is also an internet link VLAN or a GW slot VLAN on the same uplink.

Core refuses a new VPC prefix that overlaps one of the three ranges. It refuses a service or an endpoint in a VPC that already holds such a prefix, and names the range in the error. A service address has to mean the same thing in every VPC, and a source address must never be an address a tenant could hold.

The service link needs no restriction on routing profiles. The internet link brings a default route, which the public IP design leaves as an open question for profiles that carry one. The service link brings only /32s from operator pools.

### 3.2 Publishing a Service

The registry, published by the operator from its own VPC:

```text
nico-admin-cli vpc-endpoint-service create \
    --vpc c7a1e0b4-3d52-4f8a-9b6e-1f0d2a4c8e73 --name registry \
    --listener tcp:443:8443 \
    --backend 2e9b4c61-7a0d-4f35-8c12-5d6e7f809a1b \
    --backend 91d3f7a2-0b6c-4e48-a5d9-3c2b1a0f9e8d \
    --health-check http --health-port 8443 --health-path /healthz \
    --allow acme --allow globex --acceptance manual
```

The command sends a `VpcEndpointServiceCreationRequest`:

```json
{
  "vpc_id": "c7a1e0b4-3d52-4f8a-9b6e-1f0d2a4c8e73",
  "listeners": [ { "protocol": "LOAD_BALANCER_PROTOCOL_TCP", "port": 443, "target_port": 8443 } ],
  "backends": { "instance_ids": [
    "2e9b4c61-7a0d-4f35-8c12-5d6e7f809a1b",
    "91d3f7a2-0b6c-4e48-a5d9-3c2b1a0f9e8d" ] },
  "health_check": { "type": "LOAD_BALANCER_HEALTH_CHECK_TYPE_HTTP", "port": 8443, "http_path": "/healthz" },
  "access": {
    "allowed_tenant_organization_ids": ["acme", "globex"],
    "allow_all_tenant_organizations": false,
    "acceptance": "VPC_ENDPOINT_ACCEPTANCE_MANUAL"
  },
  "metadata": { "name": "registry" }
}
```

Core stores the service as `pending`, owned by the tenant organization of the VPC, on the lowest free address of `service_pool`, here `100.80.0.40`. In the same transaction it gives each backend's DPU a provider service link for the VPC, or keeps the one that DPU already has. The service's listeners are fixed once it is created.

`access` says who may connect. `allowed_tenant_organization_ids` lists up to 256 tenant organizations. `allow_all_tenant_organizations` opens the service to every tenant at the site, which is what an operator service usually wants. `acceptance` is `AUTOMATIC` or `MANUAL`, and `MANUAL` when left out.

A tenant publishes a service the same way from its own VPC.

Core refuses a service when:

1. The site has no `[service_links]` section, the VPC is not an FNN VPC, or one of the VPC's prefixes overlaps one of the three ranges.
2. A backend does not exist, belongs to another tenant organization than the VPC, or has no interface in the VPC.
3. It has no listener or more than 8, two listeners share a protocol and port, or two listeners go to the same backend port.
4. It has more than 64 backends or names one twice.
5. The allow list has more than 256 entries, an empty entry or a repeated one.
6. A listener's backend port already answers for another service on one of the backends. A backend's DPU matches a reply on the backend's address and port alone, so it could not tell which of two services the reply belongs to. The error names the other service and asks for another target port.
7. `service_pool` has no free address, a backend's DPU has no free service VLAN, or `link_pool` has no free /31. These are answered with `RESOURCE_EXHAUSTED`.

### 3.3 Backends and Health

A service names its backends as a list of instance ids in `backends.instance_ids`. Each backend is an instance with an interface in the service's VPC. Core reads the backend's private address from that interface, so the request carries no address.

The health check is the load-balancer design's `LoadBalancerHealthCheck`. Each backend's DPU runs it against its local backend from inside the VPC, with the instance's gateway address on that DPU as the source. Zero values mean the defaults: a TCP connect to the first listener's target port every 5 seconds with a 5 second timeout, healthy after 3 passes and unhealthy after 2 failures. An HTTP check gets `http_path`, and any 2xx or 3xx status passes.

A backend's DPU announces the service /32 only while its check passes. The service's status lists each backend with `HEALTHY`, `UNHEALTHY` or `UNKNOWN` and the DPU's message.

A service is `ready` while at least one backend's DPU reports the rules applied and the address announced. One announcing backend is enough. A service with no healthy backend is `pending`, and so is a service without backends, whose message reads `it has no backend`.

When a backend instance is deleted, Core takes it out of every service that names it and frees its provider link.

### 3.4 Endpoints and Acceptance

acme asks for an endpoint in `prod`:

```text
nico-admin-cli vpc-endpoint create \
    --vpc 9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10 \
    --service 5f0c9d3e-8a47-4b12-b6f1-0e2d4c6a8b90 --name registry
```

```json
{
  "vpc_id": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
  "service_id": "5f0c9d3e-8a47-4b12-b6f1-0e2d4c6a8b90",
  "metadata": { "name": "registry" }
}
```

The services a tenant organization may connect to are found with `FindVpcEndpointServiceIds` and its `available_to_tenant_organization_id` filter. A request for a service that does not allow the VPC's tenant organization is answered `NOT_FOUND`, as if the service did not exist.

The REST API has no acceptance exchange between tenants today, so this one is new:

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant A as acme<br/>(consumer)
    participant N as NICo Core
    participant O as site-ops<br/>(provider)
    participant D as DPUs of prod
    A->>N: CreateVpcEndpoint<br/>for service registry
    N->>N: acme on the allow list,<br/>VPC prod eligible
    N-->>A: pending-acceptance
    O->>N: FindVpcEndpointIds<br/>by service_id
    N-->>O: acme, pending-acceptance
    O->>N: AcceptVpcEndpoint
    N->>N: consumer links and<br/>source addresses for<br/>prod's instances
    N-->>A: pending
    D->>N: fetch config
    D->>N: endpoint applied
    N-->>A: ready, address<br/>100.80.0.40
```

With `acceptance: AUTOMATIC`, Core accepts the endpoint in the transaction that creates it. The provider lists the connections of its service with the `service_id` filter of `FindVpcEndpointIds`. `AcceptVpcEndpoint` and `RejectVpcEndpoint` take a `VpcEndpointDecisionRequest` with the endpoint's id and an optional `service_tenant_organization_id`. When that field is set and names another organization than the service's owner, the call is answered `NOT_FOUND`. The layer that calls Core for a tenant sets it to the caller's organization.

Core refuses to create an endpoint when:

1. The service does not exist, is deleted, or does not allow the VPC's tenant organization. All three are answered `NOT_FOUND`.
2. The VPC is not an FNN VPC, or one of its prefixes overlaps one of the three ranges.
3. The VPC is the service's own VPC. An endpoint connects another VPC to a service.
4. The VPC already has an endpoint for the service or an endpoint with the same name.
5. The VPC has `max_endpoints_per_vpc` endpoints. Endpoints in every state count, `rejected` ones included.

Accepting an endpoint gives every instance of the VPC a consumer link on its DPU and a source address for each of its interfaces in the VPC. Core refuses the acceptance with `RESOURCE_EXHAUSTED` when a DPU has no free service VLAN, `link_pool` has no free /31 or `source_pool` has no free address, and refuses it when an instance of the VPC has no DPU. With automatic acceptance the same refusals apply to the creation. Accepting an endpoint that is already accepted changes nothing. A `rejected` endpoint cannot be accepted: the consumer deletes it and creates a new one.

An endpoint belongs to the whole VPC. Every instance in it can reach the service, subject to its security group. An instance that joins the VPC later gets its consumer link and source addresses when its DPU next fetches its network config, and so does an interface added to an instance later. If the DPU has no free VLAN or a pool is empty at that moment, Core tries again on the DPU's next request, and the VPC's accepted endpoints read `error` and name the DPU until it has its link and a source address for every interface (section 3.12).

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    new(["created"]) --> pa["pending-acceptance"]
    new -->|"auto-<br/>accepted"| p["pending"]
    pa -->|"accepted"| p
    pa -->|"rejected"| rej["rejected"]
    p -->|"DPUs applied,<br/>backend healthy"| r["ready"]
    r -->|"DPU pending or<br/>no backend"| p
    p -->|"DPU error"| e["error"]
    e -->|"reported<br/>again"| p
    p -->|"revoked"| rej
    r -->|"revoked"| rej
    e -->|"revoked"| rej
    pa -->|"deleted"| d["deleting"]
    p -->|"deleted"| d
    r -->|"deleted"| d
    e -->|"deleted"| d
    rej -->|"deleted"| d
    d -->|"every DPU<br/>dropped it"| gone(["removed"])
```

The provider can reject an endpoint that is `pending-acceptance`, `pending`, `ready` or `error`. Rejecting an accepted endpoint revokes it. The endpoint reads `rejected` at once and no DPU is sent it any more. The consumer can delete an endpoint in any state. Section 3.12 describes each state and what the status says in it.

### 3.5 The Service Link

For each VPC with an accepted endpoint, an instance's DPU gets one consumer link. For each VPC in which its instance is a backend of a service, it gets one provider link. A link is one sub-interface of the configured uplink in the VPC's VRF, on the DPU's lowest free service VLAN, with the lowest free /31 of `link_pool` and an eBGP session to the leaf address of that /31. The construction is that of the public IP design's internet link. The two link types use separate VLAN lists and separate sub-interfaces. Translation rules are bound to their sub-interface, so a host's public IP rules and its service rules never see each other's packets (check V3).

A VPC can both publish services and have endpoints. On a DPU whose instance is a backend in that VPC, the VPC takes two service links, one for each role, and two VLANs from the list. A backend's reply rule and a source rule for the same private address would otherwise sit on one sub-interface. On separate sub-interfaces the two never meet, and routing picks the link: source addresses are reached through the provider link, service addresses through the consumer link (check V7).

The leaf side of one link, for the tray port of bastion-1's DPU:

```text
interface swp12.2980
 vrf services
 ip address 100.126.12.44/31
!
ip route 100.96.0.0/12 blackhole vrf services
ip prefix-list SVC-FROM-TRAYS seq 10 permit 100.80.0.0/16 ge 32
ip prefix-list SVC-FROM-TRAYS seq 20 permit 100.96.0.0/12 ge 32
ip prefix-list SVC-TO-TRAYS seq 10 permit 100.80.0.0/16 ge 32
ip prefix-list SVC-TO-TRAYS seq 20 permit 100.96.0.0/12
!
router bgp 65100 vrf services
 neighbor SVC-TRAYS peer-group
 neighbor SVC-TRAYS remote-as external
 neighbor 100.126.12.45 peer-group SVC-TRAYS
 address-family ipv4 unicast
  network 100.96.0.0/12
  neighbor SVC-TRAYS prefix-list SVC-FROM-TRAYS in
  neighbor SVC-TRAYS prefix-list SVC-TO-TRAYS out
 exit-address-family
```

The leaf accepts only /32s from the two pools. It sends trays every service /32 it knows and the source pool's aggregate. Each DPU then filters what it installs (sections 3.6 and 3.7), so the leaf needs no per-tenant policy. Tray sub-interfaces in the `services` VRF run strict reverse-path filtering, as in the internet VRF. NICo does not configure the leaf. Open question 9 covers how the leaf's side of each /31 is put in place.

The VPC's export to EVPN excludes each service link's /31 and every /32 the DPU can announce on a service link. Routes learned on a service link carry the leaf's AS in their path, and the export policy's AS-path rule already drops those. If a learned service /32 reached EVPN, every VPC peered with the consumer would reach the service through the consumer's DPU. An endpoint is not transitive, and the exclusion is what keeps it so.

### 3.6 The Consumer's DPU

On bastion-1's DPU, for VPC `prod`:

```yaml
interface:
  p0_if.2980:
    type: sub
    base-interface: p0_if
    vlan: 2980
    ip:
      address:
        100.126.12.45/31: {}
      vrf: vpc_2024501
    acl:
      svc_dnat_2024501_2980: { inbound: {} }
      svc_snat_2024501_2980: { outbound: {} }
acl:
  svc_dnat_2024501_2980:
    type: ipv4
    rule:
      '1':
        match:
          ip:
            dest-ip: 100.96.3.17/32
            protocol: tcp
            source-ip: 100.80.0.40/32
            source-port: { '443': {} }
        action: { dest-nat: { translate-ip: { 10.20.1.5: {} } } }
  svc_snat_2024501_2980:
    type: ipv4
    rule:
      '1':
        match:
          ip:
            source-ip: 10.20.1.5/32
            protocol: tcp
            dest-ip: 100.80.0.40/32
            dest-port: { '443': {} }
        action: { source-nat: { translate-ip: { 100.96.3.17: {} } } }
```

This is the one-to-one rule pair of the public IP design with a source address where the public IP was, and with a narrower match. There is one pair per instance interface, accepted endpoint and listener. The outbound rule translates only a packet from the interface's address to that service address, protocol and port. The inbound rule translates only a reply from that service address, protocol and port to the source address. No port is rewritten. An instance with two interfaces in a VPC that has three endpoints with two listeners each gets twelve pairs.

A packet that enters the link from any other source keeps the source address as its destination. That address has a blackhole route in the VRF, so the packet is dropped on the DPU.

In the VPC's BGP instance on the DPU:

- The leaf session on the consumer link accepts exactly the service /32s of the VPC's accepted endpoints. The filter is a prefix list the agent renders from the network config. A VPC with no endpoint for a service never installs a route to it, and nothing a host does can change that.
- For each accepted service address the VRF also holds a blackhole static at the administrative distance FNN already uses for the site's null routes. When every backend is unhealthy and the /32 is withdrawn, traffic to the service address is dropped on the DPU. Without the static it would follow whatever less specific route the VPC has, such as a profile's default (check V4).
- The DPU announces the source addresses of its own instance's interfaces. Each is a blackhole static, redistributed through a route map that lets it out only on this link. The DPU announces nothing else on a consumer link.
- A DPU can hold a consumer link and a provider link at once, when its instance has interfaces in both VPCs. The service /32 the DPU announces on the provider link then comes back from the leaf on the consumer link with the DPU's own AS in the path, and BGP would drop it as a loop. Every consumer session therefore accepts one occurrence of the DPU's own AS. The prefix list still limits what it accepts to the accepted service /32s, so nothing else the DPU announces can return this way (check V11).

Only the interface's own address gets a source address. An address a host announces through host BGP has no rule, so its packets leave the link with a private source and the leaf's reverse-path filter drops them.

A DPU that renders translation rules on a service link runs HBN's NAT in `dynamic` mode with reflexive ACLs enabled, the same system settings a DPU with an internet link uses.

### 3.7 The Provider's DPU

On reg-2's DPU, for VPC `registry`, the provider link carries the load-balancer design's listener and reply rules:

```yaml
acl:
  svc_dnat_2024610_2980:
    type: ipv4
    rule:
      '1':
        match: { ip: { dest-ip: 100.80.0.40/32, protocol: tcp, dest-port: { '443': {} } } }
        action: { dest-nat: { translate-ip: { 10.20.1.12: {} }, translate-port: { '8443': {} } } }
  svc_snat_2024610_2980:
    type: ipv4
    rule:
      '1':
        match: { ip: { source-ip: 10.20.1.12/32, protocol: tcp, source-port: { '8443': {} } } }
        action: { source-nat: { translate-ip: { 100.80.0.40: {} }, translate-port: { '443': {} } } }
```

There is one pair per listener of each service the instance backs in the VPC. The reply rule matches on the backend's address and port alone, which is why a backend port answers for one service (section 3.2).

The DPU announces the service /32 only while the backend's health check passes. The /32 is always in the prefix list the leaf session lets out, and it originates as a blackhole static only while the check passes. The leaf spreads consumers across the backends that announce the address. On the provider link the DPU accepts only the source pool's aggregate from the leaf, so a backend can answer any consumer and can route to nothing else in the `services` VRF.

A backend replies to a source address, and the reply has to leave on the interface the request arrived on. A host with one interface does this by itself. A host with interfaces in several VPCs needs a route for the source pool through the interface that backs the service, or its replies follow the default route into another VPC and are lost. NICo does not configure routes on the host, so the service's documentation states the source pool. The health check does not cover this: the check comes from the DPU, and the host answers it on the right interface either way.

The backend sees each consumer as its source address. That address stays with the interface while its VPC has an accepted endpoint, so the provider can log it and write security group rules against the source pool.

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

Outside each VPC's own VRF, a packet carries only a service address and a source address, both from operator pools. The rules that put them there are static, bound to one sub-interface, and written for both directions, so no rule needs a connection table to find the way back (check V1).

- **Consumer and provider use the same prefix.** Works. Neither VRF holds a route of the other (section 2.3).
- **Two consumers use the same prefix.** Works. Each interface has its own source address.
- **Two VPCs with the same prefix on one DPU.** Each VPC's rules are on its own sub-interface. The guard rails the overlapping-prefix design (`designs/networking/vpc-nat-overlapping-prefixes.md`) puts on port translation do not count service links, and Core does not refuse this case. Check V2 covers it, including a DPU that also has port translation active on an internet link.
- **The limit.** No VPC prefix can overlap the service pool, the source pool or the service link pool (section 3.1). The operator picks ranges tenants are unlikely to want.

### 3.10 Security Groups

Security groups filter at the instance's interface, on the same DPU as the translation and on the private side of it. Nothing about them changes, and neither side's group opens anything by itself.

- **Consumer.** An egress rule to the service address and listener port. With stateless rules the consumer also permits the return traffic from the service address. With `stateful_egress`, where the site enables it, the return is permitted automatically.
- **Provider.** An ingress rule from the source pool to the backend's target port, and one for the health check, which comes from the DPU's gateway address on the backend's interface as in the load-balancer design.

The endpoint decides whether a route exists, and the security group decides which of the VPC's instances may use it. Core does not edit either group. Open question 4 asks whether it should require one.

A provider that needs to tell consumers apart at layer 3 cannot do it from the source pool alone. Open question 3 asks whether a connection should show the provider its source addresses.

### 3.11 Network Config and Status

Core adds the DPU's service links to its network config. `ManagedHostNetworkConfigResponse` gains `repeated ServiceLink service_links`, next to the `gw_config_version` string that the public IP design adds to identify what the DPU is asked to render.

```protobuf
enum ServiceLinkRole {
  SERVICE_LINK_ROLE_UNSPECIFIED = 0;
  SERVICE_LINK_ROLE_CONSUMER = 1;
  SERVICE_LINK_ROLE_PROVIDER = 2;
}

message ServiceLink {
  string vpc_id = 1;
  uint32 vni = 2;                         // the VPC's L3 VNI
  GwSlotConfig slot = 3;                // uplink, vlan_id, address (DPU), gateway (leaf)
  uint32 peer_asn = 4;                    // ASN of the leaf's services VRF
  ServiceLinkRole role = 5;
  ServiceConsumerRender consumer = 6;
  ServiceProviderRender provider = 7;
}

message ServiceConsumerRender {
  repeated ServiceSourceMapping sources = 1;     // private_address, source_address
  repeated ServiceEndpointRender endpoints = 2;  // id, service_id, service_address, listeners
}

message ServiceProviderRender {
  string source_pool = 1;                        // the only prefix accepted from the leaf
  repeated ServiceBackendRender services = 2;    // id, service_address, backend_address,
                                                 // listeners, health_check
}
```

Exactly one of `consumer` and `provider` is set. A consumer link is sent only while its VPC has an accepted endpoint, and a provider link only while its instance is a backend of a service. The service links are part of what `gw_config_version` covers on a tray DPU, so any change to a link raises the version. As in the public IP design, the version is a number that never repeats, even when the links return to an earlier state.

The agent reports through the fields the sibling designs add to `DpuNetworkStatus`: `applied_gw_config_version` and one `GwObjectStatus` per object in `gw_objects`. This design adds two kinds:

```protobuf
enum GwObjectKind {
  // ...existing kinds...
  GW_OBJECT_KIND_VPC_ENDPOINT_SERVICE = 5;  // a ServiceBackendRender on a provider link
  GW_OBJECT_KIND_VPC_ENDPOINT = 6;          // a ServiceEndpointRender on a consumer link
}

message GwObjectStatus {
  GwObjectKind kind = 1;
  string id = 2;
  GwObjectState state = 3;             // PENDING, READY or ERROR
  string message = 4;
  optional bool backend_healthy = 5;     // load balancers and services
}
```

For an endpoint, `READY` means the route filter for the service address and the source rules are in place. For a service, `READY` means the rules are applied and the address is announced, and `backend_healthy` carries the health check's verdict. `ERROR` means HBN refused the rules, with HBN's message.

A report against the DPU's current links also tells Core what the DPU dropped: a deleted service, or a deleted or `rejected` endpoint, that is no longer on the links is gone from that DPU.

### 3.12 Lifecycle

Services and endpoints follow the lifecycle of the other VPC GW objects. One controller pattern serves six kinds: public IP, NAT gateway, load balancer, interconnect attachment, endpoint service and endpoint. Every status carries a state and a message with the reason.

Both kinds have the states `pending`, `ready`, `error` and `deleting`. An endpoint also has `pending-acceptance` and `rejected`. Those two are decisions of the provider, and the controller leaves an endpoint in either of them alone. The figure at the end of section 3.4 draws every transition of an endpoint, and a service uses only the four shared states, `ready` while one backend's DPU announces its address (section 3.3).

**Becoming ready.** The DPUs that render an endpoint are the DPUs of the VPC's instances, whether or not they got a consumer link. The endpoint is `ready` when each of them reports it applied and the service has at least one healthy backend. Its status shows `dpus_expected` and `dpus_applied`, and while accepted it shows the service `address` and `listeners`. The DPUs that render a service are the ones of its backends, and one of them announcing is enough (section 3.3).

What a tenant reads on an endpoint in each situation:

- Waiting for the provider: state `pending-acceptance`.
- Accepted, the VPC has no instance yet: `pending`, `no instance of the VPC has a service link yet`.
- A DPU has not applied it: `pending`, `DPU <id> has not reported it yet`, with `dpus_applied` below `dpus_expected`.
- Every DPU applied it and every backend is down: `pending`, `the service has no healthy backend`. A `ready` endpoint goes back to `pending` with this message when the last healthy backend fails, and returns to `ready` when one recovers.
- A DPU of the VPC got no consumer link, or an interface of its instance got no source address: `error`, `DPU <id>: no free service VLAN`, or `DPU <id>: source_pool is empty`. The error clears once the DPU has its link and a source address for every interface and reports the endpoint applied. The endpoint then reads `ready` if the service has a healthy backend and `pending` if it has none.
- HBN refused the rules on a DPU: `error`, `DPU <id>: <HBN's message>`. An error from one DPU wins over the others.
- Revoked or rejected by the provider: `rejected`, with no address.

**Late.** An object that is `pending` for more than 5 minutes, or `deleting` for more than 10 minutes, keeps its state and its message gains a suffix: `DPU <id> has not reported it yet, for longer than expected`. An endpoint in `pending-acceptance` or `rejected` is never late, and neither is a service without backends. An accepted endpoint whose VPC has no instance yet does count as late after 5 minutes.

**A DPU goes quiet.** A report older than `gw_report_stale_after`, 3 minutes by default, does not change an object's state. A `ready` endpoint stays `ready` and its message reads `not confirmed since 2026-12-20T10:42:07Z: DPU <id> stopped reporting`. For a service, one current `ready` report keeps it `ready` with no message, and it reads as not confirmed only when every DPU that last reported it `ready` went quiet. The health of a backend on a quiet DPU reads `UNKNOWN`, with `its DPU stopped reporting; healthy at <time>`.

**Reject and revoke.** `RejectVpcEndpoint` moves the endpoint to `rejected` in the same transaction, whatever the DPUs have applied. Core stops sending it to the DPUs. The consumer VPC's links and source addresses stay allocated until every DPU that was sent an endpoint of the VPC applied a config without it. When the VPC has no accepted endpoint left and no DPU is awaited, Core frees the VPC's consumer links and source addresses. A source address is therefore not handed to another interface while a DPU may still announce it.

**Delete an endpoint.** An endpoint that no DPU was sent, and that no DPU is awaited for, is removed at once. Otherwise it reads `deleting` with `waiting for DPU <id> to drop it` until every such DPU applied a config without it. Then the row is removed. A DPU that left the site is still waited for, until it reports or the operator records it fenced with `dpu fenced` (section 3.7 of [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320)).

**Delete a service.** Consumers go first. Core refuses to delete a service that has an endpoint in any state but `rejected`: `vpc endpoint service <id> still has endpoint <id>; reject it, or wait until its deletion finished`. It also refuses while a DPU has not dropped a `rejected` endpoint yet. Once the delete is taken, the `rejected` endpoints go with the service. The service reads `deleting` with `waiting for DPU <id> to drop 100.80.0.40`, and keeps its address and its backends' provider links until each backend's DPU applied a config without it. Then the row is removed, which frees the address. Deleting a service twice changes nothing.

**Delete a VPC.** A VPC cannot be deleted while a service or an endpoint of it exists or is still being removed from its DPUs. Deleting the VPC frees its VNI, which must not go to another VPC while a DPU still renders this one.

### 3.13 Failure Behavior

| Event | Effect |
|---|---|
| A backend stops answering | Its DPU withdraws the service /32 after the health check's failure threshold. New flows go to the other backends. |
| Every backend unhealthy | The service /32 is withdrawn everywhere. Consumers' DPUs drop traffic to it on the blackhole static. The service and its endpoints go to `pending`, the endpoints with `the service has no healthy backend`. |
| Backend host or DPU powered off | Its leaf session drops and the leaf withdraws its routes. |
| The leaf session of a consumer's DPU drops | The leaf withdraws the host's source /32s and the DPU loses its route to every service. That host cannot reach any service until the session returns. Other hosts are unaffected. |
| A backend joins or leaves | Some flows move to another backend and reset, as in the load-balancer design. The leaf's resilient hashing limits which. |
| Provider revokes an endpoint | The endpoint is `rejected` at once. Each consumer DPU removes the route and the rules when it applies its next config. |
| Agent stops on a DPU | HBN keeps the last configuration. After `gw_report_stale_after` the objects on that DPU keep their state and read as not confirmed. |
| Core unavailable | No change to any datapath. New endpoints, acceptances and revocations wait. |
| A pool or a DPU's VLAN list is used up | Creating a service or accepting an endpoint is refused with `RESOURCE_EXHAUSTED`. |

No element of the path holds state for more than one host.

### 3.14 API Surface

```protobuf
message VpcEndpointServiceAccess {
  repeated string allowed_tenant_organization_ids = 1;
  bool allow_all_tenant_organizations = 2;
  VpcEndpointAcceptance acceptance = 3;       // AUTOMATIC or MANUAL
}

message VpcEndpointServiceBackends {
  repeated common.InstanceId instance_ids = 1;
}

message VpcEndpointServiceConfig {
  common.VpcId vpc_id = 1;
  repeated LoadBalancerListener listeners = 2;  // fixed once created
  VpcEndpointServiceBackends backends = 3;
  // 4 and 5 are reserved for other kinds of backend
  LoadBalancerHealthCheck health_check = 6;
  VpcEndpointServiceAccess access = 7;
}

message VpcEndpointServiceStatus {
  VpcEndpointServiceState state = 1;            // PENDING, READY, ERROR, DELETING
  repeated LoadBalancerBackendStatus backends = 2;
  optional string message = 3;
}

message VpcEndpointService {
  common.VpcEndpointServiceId id = 1;
  string tenant_organization_id = 2;            // the owner
  string address = 3;                           // from service_pool, picked by Core
  VpcEndpointServiceConfig config = 4;
  VpcEndpointServiceStatus status = 5;
  Metadata metadata = 6;
  string version = 7;
  google.protobuf.Timestamp created_at = 8;
  google.protobuf.Timestamp updated_at = 9;
}

message VpcEndpointConfig {
  common.VpcId vpc_id = 1;
  common.VpcEndpointServiceId service_id = 2;
}

message VpcEndpointStatus {
  VpcEndpointState state = 1;   // PENDING_ACCEPTANCE, PENDING, READY, ERROR, REJECTED, DELETING
  optional string address = 2;
  repeated LoadBalancerListener listeners = 3;
  uint32 dpus_expected = 4;
  uint32 dpus_applied = 5;
  optional string message = 6;
}

message VpcEndpoint {
  common.VpcEndpointId id = 1;
  string tenant_organization_id = 2;
  VpcEndpointConfig config = 3;
  VpcEndpointStatus status = 4;
  Metadata metadata = 5;
  string version = 6;
  google.protobuf.Timestamp created_at = 7;
  google.protobuf.Timestamp updated_at = 8;
}

message VpcEndpointDecisionRequest {
  common.VpcEndpointId id = 1;
  optional string service_tenant_organization_id = 2;
}
```

- RPCs: `CreateVpcEndpointService`, `FindVpcEndpointServiceIds`, `FindVpcEndpointServicesByIds`, `DeleteVpcEndpointService`, `CreateVpcEndpoint`, `FindVpcEndpointIds`, `FindVpcEndpointsByIds`, `DeleteVpcEndpoint`, `AcceptVpcEndpoint` and `RejectVpcEndpoint`, which also revokes. Each has an `internal_rbac_rules.rs` entry for `ForgeAdminCLI` and `SiteAgent`, like the network security group RPCs.
- A service and an endpoint have no update RPC. To change a service's backends, listeners or allow list, the provider deletes it and creates it again.
- Search filters. Services: `vpc_id`, `backend_instance_id`, `state`, `tenant_organization_id` and `available_to_tenant_organization_id`. Endpoints: `vpc_id`, `service_id`, `state` and `tenant_organization_id`.
- admin-cli: `vpc-endpoint-service create|show|delete`, with `show --available-to <org>`, and `vpc-endpoint create|show|accept|reject|delete`, with `show --service <id>` for a service's connections and `--owner <org>` on `accept` and `reject`.

The allow list and the acceptance state live in Core, because they decide what a DPU renders.

### 3.15 Validation on Hardware

Each check belongs to the milestone that introduces the behavior and must pass on DPUs before that milestone merges. V1 and V2 run with hand-written NVUE before milestone 4. If either fails, the design stops there.

- **V1.** A rule pair on a service link in a tenant VRF translates both directions in hardware, and the reply is translated by its own rule with no connection state needed.
- **V2.** Two VPCs with the same prefix on one DPU, each with a service link, send from the same private address and port to the same service address at the same time, and the two flows stay apart. Repeated with distributed egress active on an internet link of the same DPU.
- **V3.** A service link and an internet link in one VRF: an address with a public IP and a source address is translated by the rules of the link its packet leaves on, and by no others.
- **V4.** The consumer link installs only the accepted service /32s. When a /32 is withdrawn, traffic to it is dropped on the DPU and does not follow the VPC's default.
- **V5.** A packet that enters the consumer link from a source that is not an accepted service address and listener port is not translated and is dropped on the source address's blackhole route.
- **V6.** A backend port that serves a public VIP on an internet link and a service address on a service link: both translate, each on its own link.
- **V7.** A VPC with both roles on one DPU: replies to consumers and the VPC's own connections to another service each leave on the right link with the right source.
- **V8.** No other DPU, in the VPC or in a peered VPC, learns a service link prefix, a source /32 or a service /32. A VRF without a service link renders byte for byte as before.
- **V9.** Strict reverse-path filtering in the `services` VRF drops a spoofed source address and accepts replies from every path of a service address.
- **V10.** A released source address or service address is never announced by two DPUs.
- **V11.** A DPU with a provider link and a consumer link for the same service: the consumer VRF installs the service /32 it learns back from the leaf, and a host behind that DPU reaches the service through the leaf.

### 3.16 Compatibility and Migration

A migration adds the service, endpoint and service link tables. The `[service_links]` section is optional. The network config and status fields are optional and ignored by older agents, whose endpoints stay `pending` with a message that names the DPU. Nothing existing changes, and a VRF without a service link renders as before.

A site that serves tenants through a shared-service route target today can keep it.

### 3.17 Implementation Milestones

Each step is its own pull request, touches at most two of the review domains in `AGENTS.md`, and leaves the tree working on a site without a `[service_links]` section. Milestones 4 to 6 come after the public IP design's link and one-to-one milestones and the load-balancer design's listener and health-check milestones.

1. This document.
2. Schema: service, endpoint and service link tables.
3. Core: `VpcEndpointService`, `VpcEndpoint`, allow list, acceptance, the `[service_links]` section, RPCs, RBAC and admin-cli.
4. Core: service link allocation, source addresses and the network config fields for both roles.
5. Agent: the consumer link, its rules, route filter, blackhole statics and EVPN exclusion, and the provider link with listener rules and health-conditional announcement, with golden files under `crates/agent/templates/tests`. Checks V1 to V9 and V11.
6. Core: the service and endpoint controllers on the shared lifecycle, revocation and release. Check V10.
7. REST: tenant routes under `/v2/org/{org}/nico` for both objects, with the same validation and status as the gRPC API, reaching Core through site workflows as `vpc-peering` does. `vpc-endpoint-service` and `vpc-endpoint` take `POST` and `GET` on the collection and `GET` and `DELETE` on `/{id}`. `POST` on `vpc-endpoint/{id}/accept` and `vpc-endpoint/{id}/reject` records the provider's decision, with `service_tenant_organization_id` set to the caller's tenant organization.

Section 7 lists what follows.

## 4. Technical Considerations

### 4.1 Security

The hosts on both sides are untrusted. Everything below is enforced on a DPU or on the leaf.

- **A VPC without an endpoint reaches a service.** Its DPUs have no service link, or have one whose route filter does not list the service address. The filter is DPU configuration that Core renders. A host cannot add the route through host BGP, because Core refuses pools that overlap the site's anycast prefixes.
- **A consumer reaches more than the service.** The consumer's VRF holds one /32 per endpoint, and its DPU translates only packets to the service's listener ports. The backend's DPU translates only the listener ports, and anything else addressed to the service address matches no rule there.
- **A provider reaches into a consumer.** A backend's packets are translated only when they come from a listener's target port, and anything else leaves with a private source that the leaf drops. On the consumer's DPU a packet is translated back to an interface only when it comes from the address and listener port of a service the VPC has an accepted endpoint for (check V5). It is then subject to the consumer's security group like any reply.
- **A host spoofs another interface's source address.** A spoofed private source matches no rule and leaves untranslated. The leaf's strict reverse-path filter drops it, and it drops a forged source address for the same reason.
- **A peered VPC or a customer network rides along.** The EVPN exclusion keeps service routes on the host's own DPU, so they reach no peer and no interconnect attachment.
- **A tenant learns about services it should not see.** Creating an endpoint for a service that does not allow the tenant is answered as if the service did not exist, and the `available_to_tenant_organization_id` filter lists only services that allow the tenant. A decision on an endpoint of another organization's service is answered as if the endpoint did not exist.
- **A revoked consumer keeps access.** Core stops sending the endpoint at once, and each DPU drops the route when it applies its next config. The VPC's links and source addresses stay held until every DPU did.
- **An address is reused too early.** Section 3.12.

### 4.2 Observability

Per endpoint: state, message, `dpus_expected` and `dpus_applied`, and the DPU the message names. Per service: state, message, and per backend the health and the DPU's message. The provider lists the connections of a service by state.

### 4.3 Scale

- **Leaf.** One more VLAN list per tray port. The `services` VRF holds one /32 per service address path and one /32 per instance interface in a VPC with an accepted endpoint. A site with 4,000 such interfaces carries 4,000 more /32s in that VRF.
- **Service links per DPU.** One per VPC and role, on one uplink, up to the length of `vlans`. A VPC that both publishes and consumes on one DPU uses two.
- **Consumer DPU.** Two rules per instance interface, endpoint and listener, and one prefix-list entry per endpoint. With 32 endpoints of 8 listeners each, an interface takes 512 rules. An ACL holds at most 65,535 rules. The cap on `max_endpoints_per_vpc` (section 3.1) keeps the worst case, 17 interfaces and 481 endpoints of 8 listeners, within it. Nothing grows with the number of services at the site or with the number of consumers of a service.
- **Provider DPU.** Two rules per listener, whatever the number of consumers.
- **Endpoints per VPC.** Capped by `max_endpoints_per_vpc`.
- **Service.** At most 8 listeners, 64 backends and 256 allowed organizations. The usable backends are also bounded by the leaf's ECMP width for one prefix.
- **Throughput.** Both translations are per-packet rewrites on the two hosts' own DPUs, so a flow is limited by those DPUs and the fabric.

### 4.4 Acceptance Criteria

1. A provider publishes a service with two backends. A consumer on the allow list creates an endpoint, the provider accepts it, and instances in the consumer's VPC reach the service on its listener port once the endpoint is `ready`.
2. The same works when the consumer's VPC, the provider's VPC and a second consumer's VPC all use one prefix, with identical private addresses in use at the same time.
3. An instance in a VPC without an endpoint cannot reach the service address. An instance in a VPC peered with the consumer cannot either.
4. A consumer cannot reach any other port or address of the provider's VPC, and a backend cannot reach an instance in a VPC that has no endpoint for its service.
5. A backend whose health check fails stops getting new connections. With no healthy backend, consumers' packets are dropped on their own DPUs and the endpoints read `pending` with the reason.
6. Revoking an endpoint makes it `rejected` at once and removes the route from every DPU of the consumer's VPC with its next config.
7. A service cannot be deleted while it has an endpoint that is not `rejected`, and a VPC cannot be deleted while it has a service or an endpoint.
8. A released source address is not announced by two DPUs.
9. Sites without a `[service_links]` section behave as before, and existing FNN tests pass unchanged.
10. An instance whose DPU has no free service VLAN keeps the VPC's accepted endpoints in `error`, naming the DPU, until the DPU has a link. An interface that gets no source address does the same until it has one. Core refuses to start with `max_endpoints_per_vpc` above 481.

## 5. Alternatives Considered

The three placements of the datapath, side by side:

| | Leak a /32 between VRFs | Translate on each side's own DPU (chosen) | Translate on the GW DPUs (gateway DPUs) |
|---|---|---|---|
| Mechanism | The provider exports the service /32 under a service route target that consumers import. The provider imports the consumers' routes for the return path. Filters limit the rest. | Source rule on the consumer's DPU, listener rule on the backend's DPU, routed through the leaf's `services` VRF. | Each consumer VPC gets a gateway VRF on the GW DPUs, joined over EVPN. The GW DPU translates source and destination. |
| Overlapping prefixes | Fail. The provider's VRF needs a route back to every consumer, so no two consumers can overlap and none can overlap the provider. | Work between consumer and provider and between consumers. | Work between a consumer and the provider. Port translation shares one connection-tracking zone, so the VPCs on the GW DPUs cannot overlap each other. |
| What the other side can route to | The provider holds routes to every instance of every consumer. Isolation rests on filters. | One /32 on the consumer side, the source pool on the provider side. | One /32 on the consumer side. |
| State and failure | None. | Static rules. A failure touches one host. | Per flow, on the GW DPU that holds it. Flows reset when it fails. |
| Path and capacity | Direct over EVPN, in hardware. | Through the leaf, in hardware. Grows with the hosts. | Every flow detours through one DPU. |
| Cost | Nothing new on the leaf. No pools. | A second VLAN list on tray ports, three operator ranges, one source address per interface. | GW hosts, and a VLAN on the GW DPUs per consumer VPC. |

**Route leaking.** It is the cheapest path and it exists today in two forms, peering and the shared-service route target. It cannot serve overlapping consumers: the provider's routing table must hold every consumer's addresses. It stays the right tool for services whose consumers never overlap and where the operator accepts isolation by filter.

**The GW DPUs doing both translations.** It is the load-balancer design's NAT gateway turned inward. It is the only one of the three that could serve a consumer with no DPU of its own, if that VPC's routes can reach the GW DPUs. It brings back what the sibling designs avoid: a shared device sized for the sum of every consumer's traffic, per-flow state that resets when a GW DPU fails, and the overlap limit of port translation.

**Port translation to one source address per DPU.** One address per DPU and VPC, like a NAT gateway's egress address in the public IP design, would save source addresses. It keeps state, and its connection-tracking zone is shared across VRFs, so overlapping VPCs on one DPU would collide. Source addresses are private space, and one per interface is cheap.

**Reuse the internet link and the internet VRF.** No second VLAN list. But the internet link's default route would carry any VPC with a link to any service address, the service would see the consumer's public egress address, and VPCs whose profile brings a default could have no endpoints at all.

**A service-VPC slot per consumer.** Service-VPC slots attach a workload that runs on the consumer's DPU to a VPC. A proxy in a slot could front a remote service, but it is a second datapath on every consumer DPU, slots are unavailable with `tenant_prefix_overlap_enabled`, and the proxy would still need a path to the provider that does not exist.

**Peering with security groups.** Available today. Both VPCs learn all of each other's routes, the prefixes cannot overlap, and peering between tenants needs a provider admin.

## 6. Relationship to Other Work

- **[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).** The tracking issue for VPC services. Service endpoints are one more of them.
- **VPC public IPs and internet egress.** Supplies the link construction, the one-to-one rule pair, the EVPN exclusion and the report of what a DPU applied. A `PublicIp` is not used: service and source addresses come from their own pools and are announced to another leaf VRF.
- **VPC load balancing.** Supplies listeners, health checks and conditional announcement. The NAT gateway is unrelated: a service /32 is more specific than any default, so a VPC can have both.
- **VPC interconnect.** Independent. An endpoint is not reachable from an attachment in v1.
- **[#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) (External VPC providers).** A proposal. An External VPC has no DPU, so it can neither hold an endpoint nor publish a service in v1.
- **Service VPCs** (`designs/service-vpc`). A different problem: a client that runs on the DPU and attaches to a VPC through a slot. A slot's interface gets no source address in v1.
- **Shared-service route targets and VPC peering.** Unchanged, and still the way to connect VPCs that should share a routing table.
- **Network security groups.** Unchanged, applied on the private side of both translations.
- **NAT with overlapping prefixes** (`designs/networking/vpc-nat-overlapping-prefixes.md`). Its guard rails apply to port translation and do not count service links. Check V2 here and its check N1 ask the same question.

## 7. Later Work

- A service backed by a `LoadBalancer` of the same VPC. Field 4 of `VpcEndpointServiceConfig` is reserved for it.
- A service the operator announces from outside NICo, for systems that do not run on NICo instances. Field 5 is reserved for it.
- Update RPCs for a service's backends, health check and access.
- A DNS name per endpoint and an operator-set name per service, through the VPC DNS design.
- A `services` part in the instance status with the instance's source addresses and endpoints.
- A hold-down before a recovered backend is announced again.
- An endpoint address from the consumer's own prefix.
- Service links on both uplinks of a DPU.
- Metrics for endpoints not `ready` and for the time from acceptance to `ready`.

## 8. Open Questions

1. **One link type or two.** The service link repeats the internet link in a second leaf VRF. Should the two share one network config message with a role, and one VLAN list that the operator splits between the VRFs?
2. **Where authorization lives.** The allow list and acceptance are in Core in this design. The Service VPC design leaves authorization to the layer above NICo. Which applies here?
3. **Consumer identity at the provider.** Should a connection show the provider the consumer's source addresses, so it can filter and account per consumer? That also tells the provider how many interfaces the consumer has.
4. **Security group requirement.** Should Core refuse an endpoint in a VPC whose instances have no effective security group?
5. **Endpoints for part of a VPC.** An endpoint covers every instance of its VPC. Is a selector for some instances worth its cost, given that security groups already narrow who can use it?
6. **Source address aggregation.** Source addresses are /32s in the `services` VRF. Should Core allocate them in blocks per leaf so the fabric carries aggregates?
7. **Consumers without a DPU.** Flat and External VPCs cannot hold an endpoint in v1. Should the [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) contract gain a capability for it, or are the GW DPUs the place?
8. **ICMP.** The rules match TCP and UDP ports, so ICMP errors addressed to a service address or to a source address are not translated. Is that acceptable for v1 when both links carry the same MTU?
9. **The leaf's side of a link.** Core picks a link's /31 from a site-wide pool when the link is created, and the leaf has to hold the even address on the matching tray port and VLAN. Should Core pick the /31 from a plan keyed by leaf port, so the leaf can be configured once, or should the leaf be driven from what Core allocated?
