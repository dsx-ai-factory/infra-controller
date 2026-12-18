# VPC Interconnect

## Software Design Document

Revision history: 0.1 (2026-12-10), first draft. 0.2 (2026-12-11), provider rules now match [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840), the DPU observation carries its own version, routing overrides are covered, and fixes from review.

Statements about current behavior describe `main` at commit `348bb003924d4dca35755f9477054b05b220c8eb`.

Requirement: [#10318](https://github.com/dsx-ai-factory/infra-controller/issues/10318), split out of [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).

## Summary

- An `InterconnectAttachment` connects one VPC to a customer's router, such as an office or an on-premises datacenter, over a VLAN on a dedicated port of the site's border pair, with eBGP on both border routers. The tenant asks NICo for it. The network team's automation applies it to the border routers through a small provider contract.
- NICo owns what nothing else can: the ASNs and prefixes the operator vetted, the route-target plan, the import on the VPC's DPUs, and the order in which an attachment is torn down. The border configuration stays with whatever manages the border.
- Each attachment gets its own VNI and route target. The border VRF imports the VPC's native route target and exports the customer's routes under the attachment's target, which only that VPC imports. Peering stays non-transitive.
- On the DPUs, an attachment is one more route-target import, composed by the same code as the peered-VPC imports. Creation and deletion copy VPC peering deletion: Core advances the network config of the VPC's hosts and waits for their DPUs to report the import applied or removed.
- There is no new DPU datapath and no per-tenant leaf change. A site with no interconnect provider sees no change.

## 1. Introduction

An FNN VPC can reach other NICo VPCs through peering and shared services through route targets. A tenant has no way to ask NICo to connect a VPC to its own network. [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988) lists this as one of the missing edge services, and maintainers suggested starting with it because it stands on its own.

A site can already do this by hand. The network team builds a VRF on the border routers and peers it with the customer's router, and the operator gives the VPC a routing profile that imports the VRF's route target. Nothing in NICo knows the connection exists. NICo cannot check the prefixes the customer announces, cannot show the tenant whether the session is up, and cannot clean anything up when the VPC is deleted. The route target is picked by hand, and nothing stops it from being reused while an old VRF still exports it.

This design makes the connection a NICo object and leaves the routing where it already lives: on the border routers, in EVPN, with route targets. It follows the line the sibling public IP design draws: NICo provides what only NICo can provide. Only NICo knows which hosts carry a VPC, renders their DPUs, and can tell when every one of them has applied or removed an import. The border routers belong to the network team, so NICo states what it wants through a contract and shows what the provider reports.

### 1.1 Purpose

1. An operator-managed `InterconnectPort`: a customer-facing port on the site's border pair, assigned to one tenant, with the peer ASNs and prefixes the operator has vetted for that tenant.
2. A tenant-managed `InterconnectAttachment`: one eBGP connection between one VPC and the customer's router, over one VLAN on a port.
3. A route-target scheme that gives the VPC the customer's routes and nothing else, and gives the customer the VPC's prefixes and nothing else.
4. The DPU side: one import per attachment on the VPC's DPUs, with readiness and teardown confirmed by what the DPUs report.
5. A provider contract through which the site's fabric automation applies attachments to the border routers and reports their state.

Everything is additive. With no interconnect provider configured, attachments are refused and nothing else changes.

### 1.2 Definitions

- **Border pair.** The two border routers, or border leaves, where the site's EVPN fabric meets outside networks. They already hold the VRFs that bring a default route or shared services into tenant VPCs.
- **Interconnect port.** A physical port, or a LAG, on each router of a border pair, cabled to the customer's equipment. One port has two legs, one per border router.
- **Attachment.** One VPC connected to the customer's router over one VLAN on a port. Each leg carries its own BGP session.
- **Attachment VNI.** A VNI that NICo allocates per attachment. It is the L3 VNI of the attachment's VRF on the border pair, and it forms the attachment route target `<datacenter_asn>:<attachment_vni>`, the same way a VPC's native route target is formed from its VNI.
- **Interconnect provider.** The service that applies attachments to the border routers and reports what it applied. The network operator runs it, and it holds the border credentials.

### 1.3 Scope

In scope for v1:

- IPv4 eBGP between the customer's router and both border routers, over an 802.1Q VLAN on a dedicated port.
- FNN VPCs. One attachment connects one VPC. A VPC can have several attachments, on one port or on several.
- Prefix vetting, max-prefix and session authentication.
- Per-leg status: configured, BGP state, prefixes received and accepted.

Out of scope for v1: IPv6 (open question 4), VPN tunnels over the internet, layer-2 extension, MACsec, ports shared between tenants (hosted connections), and transit between VPCs through the customer's router, which is refused (section 3.6).

#### 1.3.1 Assumptions, Constraints, Dependencies

- The border routers take part in the same EVPN fabric as the DPUs and can import and export type-5 routes between VRFs with different L3 VNIs. NICo's shared-storage pattern in `docs/manuals/vpc/tenant_connectivity.md` already relies on this.
- A router that imports a route from EVPN into a VRF does not advertise it back into EVPN. NICo's peering already depends on this, and so does the attachment.
- The site's `datacenter_asn` and route-target plan are agreed with the network team, as for routing profiles today. The attachment VNI pool is carved out of that plan, and Core refuses to start if it overlaps a VPC VNI pool (section 3.3).
- The operator cables and assigns customer ports. Cross-connect orders and letters of authorization stay outside NICo.

## 2. System Architecture

### 2.1 Where Each Edge Service Lives

The same figure appears in all three edge-service designs for [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988). This document covers the border pair.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    hosts["Tenant hosts<br/>bastion-1, db-1, web-1 to web-3"]
    dpu["Each host's own DPU<br/>public IPs, egress, load-balancer listeners<br/>(public IP and load-balancer designs)"]
    edge["Edge pair, optional<br/>shared NAT gateway, with its own<br/>leaf link (load-balancer design)"]
    leaf["Leaf internet VRF<br/>same configuration on every tray port"]
    border["Border pair<br/>interconnect VRFs (this document)"]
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
    class border focus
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
        p1["Tenant creates an attachment"] --> p2["NICo Core vets it, allocates a VNI and /31s"]
        p2 -->|"provider contract"| p3["Border pair"]
        p2 -->|"network config"| p4["DPUs of VPC prod"]
        p3 <-->|"EVPN, targets from the VNI"| p4
    end
    today ~~~ proposed
```

Today the connection exists only in the border's configuration and in a routing profile, and the two are kept in step by people. With this design both sides come from one object. NICo vets what the customer may announce, derives every route target from a VNI it allocated, and removes the import from the DPUs before that VNI can be used again.

### 2.3 The Running Example

All three designs use one tenant, `acme`:

- VPC `prod`, prefix `10.20.0.0/16`, VNI 2024501. VPC `analytics`, `10.30.0.0/16`, VNI 2024502, is peered with it. The site's `datacenter_asn` is 64512.
- acme's office network is `172.16.0.0/16` behind AS 65010. The operator has cabled port `swp31` on `border-1` and `border-2` to acme's router as port `acme-ix-1`.
- The attachment `acme-office` connects `prod` to the office over VLAN 812, with attachment VNI 4100012 and link addresses from the site's interconnect link prefix, `100.127.250.0/24`.
- The office must reach `prod` and must not reach `analytics`, and `analytics` must not learn the office's routes.

### 2.4 Routes

Each attachment comes down to two route targets:

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 280}}}%%
flowchart TB
    cust["acme's office router<br/>AS 65010, 172.16.0.0/16"]
    subgraph fabric["EVPN fabric"]
        vrf["Border VRF for acme-office<br/>VNI 4100012<br/>import 64512:2024501<br/>export 64512:4100012"]
        dpuA["DPUs of VPC prod<br/>VNI 2024501<br/>export 64512:2024501<br/>import 64512:4100012"]
        dpuB["DPUs of VPC analytics, peered<br/>VNI 2024502<br/>import 64512:2024501"]
    end
    cust -->|"announces 172.16.0.0/16"| vrf
    vrf -->|"advertises 10.20.0.0/16"| cust
    vrf -->|"172.16.0.0/16<br/>RT 64512:4100012"| dpuA
    dpuA -->|"10.20.0.0/16 routes<br/>RT 64512:2024501"| vrf
    dpuA -->|"prod's own routes,<br/>as peering does today"| dpuB
```

- The border VRF imports prod's native route target, so it learns prod's own routes and nothing else. Routes from `analytics` carry its native target, which the border VRF does not import.
- The border VRF exports the office's prefixes under the attachment route target, and only prod imports it. `analytics` imports prod's native target to reach prod's instances. If the border exported under that target, the office's routes would leak into every VPC peered with prod. Peering in NICo is not transitive, and an attachment must not make it so.
- prod's DPUs learn 172.16.0.0/16 from EVPN and do not advertise it back, so `analytics` never sees it.
- Toward the customer, the border advertises prod's prefixes as aggregates, so instance churn never reaches the customer's routing table.

### 2.5 Component Breakdown

Each piece copies a pattern NICo already has:

- **Model and API.** `InterconnectPort` and `InterconnectAttachment` in `api-model`, `api-db` and `forge.proto`, with RBAC entries, admin-cli commands and `/v2` REST resources, in the shape of the network security group objects.
- **Pools.** The attachment VNI and a link number for each leg come from integer resource pools, like the VPC VNI pool.
- **Vetting.** Remote prefixes are checked against the VPC, its peers and the site under the `tenant_prefix_overlap` lock that VPC peering and VPC prefix writers take. The check always runs, including on sites where the tenant prefix overlap checks are off.
- **DPU import.** Core resolves the attachment VNIs in `resolve_vpc_network_config`, where it resolves peer VNIs, and sends them for both host and service interfaces. The agent composes them through `RouteTargetContributions`.
- **Readiness and teardown.** A state controller in the shape of `vpc_peering_controller`, which keeps a deleting peering until every receiving DPU has acknowledged it. The DPU's report follows the `service_vpc_network_observation` contract.
- **Provider contract.** `interconnect-provider-api`, a protobuf contract, and `interconnect-provider`, a Rust trait with a gRPC client, an in-memory provider and a conformance suite, in the style of the provider contract proposed in [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840), with a generation on every call for fencing (section 3.7).
- **Interconnect manager.** One reconcile loop per configured provider makes every provider call and records what the provider reports, in the shape of the InfiniBand and NVLink monitors.

## 3. Detailed Design

### 3.1 Interconnect Ports

A provider admin creates a port after the cross-connect is in place and the customer's ownership of its ASN and prefixes has been checked. The port records what was checked, so a tenant can only ask for what the operator has vetted.

```text
nico-admin-cli interconnect-port create \
  --name acme-ix-1 \
  --tenant-org acme \
  --provider border-a \
  --leg border-1:swp31 --leg border-2:swp31 \
  --vlan-range 800-899 \
  --allowed-peer-asn 65010 \
  --allowed-prefix 172.16.0.0/16 \
  --allowed-prefix 172.17.0.0/16
```

- `tenant_org` is the only organization that can attach to the port.
- `provider` is the configured interconnect provider that owns the border pair.
- `legs` has one entry per border router, with device and interface names the provider understands. NICo stores them and never interprets them.
- `vlan_range` holds the VLANs available for attachments on the port.
- `allowed_peer_asns` and `allowed_prefixes` are what the operator checked. Attachments use a subset.

The provider reports each leg's link state and the border's ASN, which the customer needs for its side. A port with attachments cannot be deleted. Narrowing `allowed_prefixes` or `allowed_peer_asns` is refused while an attachment uses the value being removed.

### 3.2 Attachments

A tenant admin connects a VPC to a port:

```http
POST /v2/org/acme/nico/interconnect-attachment
{
  "name": "acme-office",
  "vpcId": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
  "interconnectPortId": "a3e9c0d4-71b2-4f0e-b6c8-52d1e4f9a7b3",
  "vlan": 812,
  "peerAsn": 65010,
  "remotePrefixes": ["172.16.0.0/16"],
  "maxPrefixes": 20,
  "bfd": true,
  "sessionKey": "<agreed with the customer's network team>"
}
```

Core vets the request (section 3.6), allocates an attachment VNI from the `interconnect-vni` pool and a link number per leg from the `interconnect-link` pool, and stores the attachment as `Pending`. The session key is write-only. The tenant sets it on create and rotates it with an update, Core stores it with its other credentials, and no response or log ever contains it. The REST layer handles it like any other secret field.

```json
{
  "id": "7c41e2a0-5d3b-4f6a-8e21-0b9c4d7f1a52",
  "name": "acme-office",
  "vpcId": "9b1d2f6e-4c1a-4d58-9d0e-3f2a7c5b8e10",
  "vlan": 812,
  "peerAsn": 65010,
  "localAsn": 64900,
  "remotePrefixes": ["172.16.0.0/16"],
  "advertisedPrefixes": ["10.20.0.0/16"],
  "state": "Pending",
  "dpus": { "expected": 3, "applied": 0 },
  "legs": [
    { "border": "border-1", "localAddress": "100.127.250.0/31", "peerAddress": "100.127.250.1",
      "configured": false, "bgpState": "Unknown", "prefixesReceived": 0, "prefixesAccepted": 0 },
    { "border": "border-2", "localAddress": "100.127.250.2/31", "peerAddress": "100.127.250.3",
      "configured": false, "bgpState": "Unknown", "prefixesReceived": 0, "prefixesAccepted": 0 }
  ]
}
```

The customer configures two sessions, one per leg. The attachment is `Ready` once the provider reports both legs at the attachment's current generation and every DPU of the VPC reports the import (section 3.8). A leg is `configured` when it runs the current spec, so after a change to `remotePrefixes` or `sessionKey` the attachment is `Pending` until both routers have applied it. BGP state is shown per leg and does not gate `Ready`, because the far end belongs to the customer. An attachment the customer has not configured yet is ready on NICo's side and shows `bgpState: "Active"` on both legs.

`localAsn` is the border pair's ASN, which the provider reports for the port. It can differ from the `datacenter_asn` that forms route targets.

After creation, `remotePrefixes`, `maxPrefixes`, `bfd` and `sessionKey` can change. The VPC, port, VLAN and peer ASN are fixed, and changing them means a new attachment.

### 3.3 Route Targets and the Attachment VNI

Each attachment gets a VNI and a link number per leg from two new integer pools, defined like the VPC VNI pools. Link n is the /31 at offset 2n in the site's link prefix. An IPv4 pool hands out single addresses at random and can't keep both ends of a /31 together, so this pool counts links instead:

```toml
[pools.interconnect-vni]
type = "integer"
ranges = [{ start = "4100000", end = "4100999" }]

[pools.interconnect-link]
type = "integer"
ranges = [{ start = "0", end = "127" }]

[interconnect]
link_prefix = "100.127.250.0/24"
```

For `acme-office`:

- The border VRF uses L3 VNI 4100012, imports `64512:2024501` and exports the accepted office prefixes under `64512:4100012`.
- Every DPU that carries `prod`, for an instance or for a service in a service-VPC slot, imports `64512:4100012` into prod's VRF.
- The attachment VNI goes back to the pool only after the provider no longer lists the attachment and no DPU reports the import (section 3.8).

Core refuses to start if `interconnect-vni` overlaps a VPC VNI pool. An overlap would let an attachment target equal some VPC's native target. `find_integer_overlap` already compares integer pools, but Core runs it only when a VPC's routing changes, so the check at startup is new. Core also refuses to start if any number in the link pool maps outside `link_prefix`, since link n is the /31 at offset 2n, or if `link_prefix` overlaps the site's fabric prefixes or, where the public IP design is configured, its pools and link plan.

Route targets can also be written out literally: in routing profiles, in the site's `additional_route_target_imports` and `common_internal_route_target`, and in a VPC's routing overrides. Today Core checks those only for their format. It refuses to start if any of them names `<datacenter_asn>:<vni>` with a VNI in `interconnect-vni`, and refuses a VPC routing override that names one. Such a target would import an attachment's routes into another VPC.

### 3.4 On the DPUs

Next to the peer VNIs, Core sends the VNIs whose route targets the interface's VPC imports for edge services. Here those are the VPC's attachment VNIs, and the load-balancer design's optional NAT gateway adds its gateway VNI to the same list. Field numbers are the next free ones at the time of writing.

```protobuf
message FlatInterfaceConfig {
  // ...existing fields...
  // Edge-service VNIs of this interface's VPC, imported as <datacenter_asn>:<vni>.
  repeated uint32 edge_import_vnis = 110;
}

message ManagedHostServiceInterfaceConfig {
  // ...existing fields...
  repeated uint32 edge_import_vnis = 18;
}
```

Core fills both from `resolve_vpc_network_config`, which already resolves the peer VNIs once per VPC for host and service interfaces, so a service in the VPC reaches the office as an instance does. The agent turns each VNI into `<datacenter_asn>:<vni>` and adds the targets to `RouteTargetContributions` after the site imports. `compose` keeps source order because reordering would rewrite the agent's saved NVUE configuration. Appending at the end leaves every VRF without an attachment rendered exactly as today.

prod's VRF on each of its DPUs then renders:

```yaml
route-import:
  from-evpn:
    route-target:
      64512:2024501: {}    # prod itself
      64512:2024502: {}    # analytics, peered
      64512:4100012: {}    # attachment acme-office
      auto: {}
```

Unlike `vpc_peer_vnis`, the list needs no authoritative marker. An older Core never sends it, so a rolling upgrade adds no import until Core and agent both know the field.

An older agent ignores the field yet still reports the network config version it applied, so the version alone cannot show that the import was rendered. The agent therefore reports the edge VNIs in the configuration HBN last accepted, as a complete replacement of its previous report, and names the network config version they came from, as `service_vpc_network_observation` does. A VNI leaves the report only after HBN accepts a configuration without it. A configuration the agent rendered and HBN refused changes nothing in the report, and on a host that is ingested again the first report still lists the imports of its saved configuration. The report's outer `network_config_version` isn't enough, because the agent keeps its last applied report when it skips an apply, so the two can describe different configs:

```protobuf
message DpuNetworkStatus {
  // ...existing fields...
  // 21 is proposed by the sibling public IP design. Whichever lands second takes the next free number.
  optional EdgeImportObservation edge_import_observation = 22;
}

message EdgeImportObservation {
  repeated uint32 imported_vnis = 1;            // edge VNIs in the VRFs HBN accepted
  optional string network_config_version = 2;   // the config HBN accepted them from
}
```

### 3.5 What the Border Renders

The provider renders the attachment in its own vendor syntax. For `acme-office`, border-1 would end up with configuration equivalent to this FRR fragment:

```text
vrf ia-7c41e2a0
 vni 4100012
exit-vrf
!
interface swp31.812
 vrf ia-7c41e2a0
 ip address 100.127.250.0/31
!
ip prefix-list ia-7c41e2a0-in seq 10 permit 172.16.0.0/16
ip prefix-list ia-7c41e2a0-out seq 10 permit 10.20.0.0/16
!
router bgp 64900 vrf ia-7c41e2a0
 neighbor 100.127.250.1 remote-as 65010
 neighbor 100.127.250.1 ttl-security hops 1
 neighbor 100.127.250.1 password <session key>
 neighbor 100.127.250.1 bfd
 address-family ipv4 unicast
  aggregate-address 10.20.0.0/16 summary-only
  neighbor 100.127.250.1 prefix-list ia-7c41e2a0-in in
  neighbor 100.127.250.1 prefix-list ia-7c41e2a0-out out
  neighbor 100.127.250.1 maximum-prefix 20
 exit-address-family
 address-family l2vpn evpn
  advertise ipv4 unicast route-map ia-7c41e2a0-to-fabric
  route-target import 64512:2024501
  route-target export 64512:4100012
 exit-address-family
!
route-map ia-7c41e2a0-to-fabric permit 10
 match ip address prefix-list ia-7c41e2a0-in
```

The route map keeps the link /31 and the aggregate out of EVPN, so prod learns only the office's prefixes. border-2 is the same with `100.127.250.2/31` and neighbor `100.127.250.3`.

The aggregates come from prod's prefixes in NICo. When a VPC prefix is added or removed, Core updates `advertisedPrefixes` and the manager ensures the attachment again.

### 3.6 Vetting

Core refuses an attachment, or a change to one, when:

1. The port is assigned to another organization, or the VLAN is outside the port's range or already used on it.
2. The peer ASN is not in the port's `allowed_peer_asns`.
3. A remote prefix is not inside the port's `allowed_prefixes`.
4. A remote prefix overlaps the site's fabric prefixes, the public IP design's pools where configured, a prefix of the VPC, or a prefix of any VPC peered with it. A more specific route wins over the site's null routes, so the first would send traffic for fabric addresses to the customer. The others would let the customer attract traffic meant for instances. Core runs this check holding the `tenant_prefix_overlap` lock that peering and VPC prefix writers take, so a peering or prefix created at the same moment cannot slip past it, and those writers check attachment prefixes in turn. The existing receiver-prefix checks run only when tenant prefix overlap is in use, so this one does not join them and always runs.
5. A remote prefix is a default route. A customer who wants the VPC's default to point at their network is a later capability (open question 3).
6. The VPC is not an FNN VPC, its routing profile is not in the site's `interconnect.allowed_routing_profiles`, or it has routing overrides. An override can add imports and leaks the listed profile doesn't have.
7. The VPC reuses another VPC's prefixes under the tenant prefix overlap rules. Those rules admit duplicate prefixes only for VPCs without additional route targets, and an attachment is one. The reverse holds too: a VPC with an attachment cannot take a duplicate prefix (open question 7).

While a VPC has attachments, Core also refuses to change its routing profile or give it routing overrides. A profile change moves the VPC to a new VNI, and the border VRF would keep importing the old native target.

On the border, the inbound prefix list holds exactly the accepted remote prefixes, `maxPrefixes` tears the session down when the customer announces more than agreed, and the outbound list holds only the VPC's aggregates. A customer router therefore cannot become a transit path into other VPCs, and other VPCs never learn the customer's routes.

### 3.7 Provider Contract

The provider is a gRPC service with an equivalent Rust trait, in the same style as the External VPC provider contract proposed in [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840):

| Call | Purpose |
|---|---|
| `GetCapabilities` | Contract version, provider identity, and capabilities such as `bfd` and `lag_legs`. |
| `EnsurePort`, `GetPort`, `ListPorts` | Confirm the legs exist and report their link state. The operator creates and removes ports on the switches. |
| `EnsureAttachment` | Converge one attachment to the full spec: VLAN, attachment VNI, route targets, link addresses, peer ASN, session key, accepted prefixes, advertised aggregates, max-prefix, BFD. |
| `DeleteAttachment` | Remove the attachment from both border routers. |
| `GetAttachment`, `ListAttachments` | Per leg: the generation it last realized, BGP state, prefixes received and accepted, and a message for operators. |

The rules are the ones [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) section 3.6 sets out for its provider, applied to ports and attachments:

- Calls are idempotent.
- Every `Ensure` and `Delete` carries the object's generation, which Core raises in the same transaction as each change and the delete. The provider applies calls for one object in generation order and refuses one older than the last it accepted with `ABORTED`.
- The provider keeps the id and last generation of a deleted attachment for good, and NICo never reuses attachment ids. So a late `Ensure` can't bring a VRF back, even after its VNI has gone to another attachment.
- `Get` and `List` report what is on the routers, never what was merely recorded, with the generation each leg last realized.
- The provider lists only objects created under the calling client identity.
- Every change is tagged with a request id, `<object id>:<generation>`, for audit. Ordering comes from the generation, never from the id.

The generation is there because the manager's work lock, like the InfiniBand and NVLink monitors', is a lease. Once it expires, a worker that stalled can still send a call, and arrival order would let that call undo a newer one. The conformance suite tests the fencing.

If [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) lands first, these calls can join that contract as one more object kind with no change to the rules.

### 3.8 Readiness, Teardown and States

The two halves of an attachment converge separately, and its state waits for both.

**Border.** The interconnect manager reads desired state, lists what the provider holds, ensures what is missing or changed, and writes the reported state back. It deletes only attachments NICo no longer wants that have a row in its provider object table, so it leaves alone anything it didn't create. Request ids are `<object id>:<generation>`, so a retry after a crash carries the same id and a later change never repeats an earlier one.

**DPUs.** When an attachment is created, Core advances the network config version of every host that carries the VPC, in the same transaction, with `try_update_network_config`. VPC peering deletion does the same. The attachment controller then waits until each of those hosts reports an edge import observation for the host's current network config version, the same equality check the peering controller makes, with the attachment VNI in `imported_vnis`. Like the peering controller, it reads the hosts again on every pass, so a host that joins the VPC in the meantime is waited for too. An instance created later gets the import with the rest of its network config.

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant C as NICo Core
    participant D as DPUs of prod
    participant M as Interconnect<br/>manager
    participant P as Provider and<br/>border routers
    Note over C: tenant creates the attachment,<br/>Core vets it, allocates VNI 4100012<br/>and two links, advances hosts,<br/>attachment is Pending
    D->>C: fetch config (import<br/>64512:4100012)
    D->>C: imported_vnis<br/>includes 4100012
    M->>P: EnsureAttachment<br/>(spec, generation 1)
    Note over P: border VRF, BGP,<br/>route targets
    M->>P: ListAttachments
    P-->>M: legs at generation 1,<br/>BGP Active
    C->>C: Ready
    Note over P: customer<br/>configures its side
    P-->>D: 172.16.0.0/16 under<br/>64512:4100012
    M->>P: ListAttachments
    P-->>M: legs Established,<br/>1 prefix accepted
```

```mermaid
stateDiagram-v2
    [*] --> Pending: created and vetted
    Pending --> Ready: both legs at the current generation, every DPU of the VPC reports the import
    Pending --> Error: provider refused the spec
    Ready --> Pending: spec changed
    Error --> Pending: spec changed or retry succeeded
    Ready --> Deleting: tenant deletes
    Pending --> Deleting
    Error --> Deleting
    Deleting --> [*]: provider no longer lists it, no DPU reports the import, VNI and link numbers released
```

Deletion copies `vpc_peering_controller`. The delete request advances the same hosts' network config versions and records a deletion version, in one transaction. The provider removes the VRF from both border routers and the DPUs drop the import, in parallel. The controller deletes the row and releases the VNI and the link numbers only when both are done, and the provider has accepted the delete at the deletion's generation. An empty listing isn't enough: an `EnsureAttachment` delayed on its way would find no fence and could bring the VRF back after the VNI moved on. A delete for an attachment the provider never saw is accepted and remembered like any other. Releasing on either alone is unsafe. If a DPU still imported `64512:4100012` when the VNI went to another tenant's attachment, prod would learn that tenant's routes. If the provider still held the old VRF, it would keep exporting under a target that now belongs to someone else.

A host whose agent sends no `edge_import_observation` counts as clear once it reports the deletion's version, because an agent that does not send it never rendered the import. A VPC cannot be deleted while it has attachments.

A force-deleted host never goes through release, and its DPU keeps its saved HBN configuration, imports included. Core keeps out of the pool every VNI whose import it rendered for that host and the host hasn't reported gone, including imports the host applied but never got to report, until the host is ingested again and reports them gone, or a provider admin confirms its DPU was reimaged. Shutting its ports isn't enough: the saved configuration comes back when they reopen, and the import would learn routes from whichever attachment got the VNI next.

### 3.9 Redundancy and Failure

No DPU holds interconnect state beyond the import, so both border routers carry every attachment, active/active. The customer gets two sessions and two paths, and prod's DPUs learn the office's prefixes from both border VTEPs and spread traffic across them.

| Failure | Effect |
|---|---|
| One leg's link or session | That border router withdraws the customer's routes and DPUs keep using the other. With BFD this takes about a second, otherwise the BGP hold time. The attachment stays `Ready` and shows the leg's state. |
| One border router | Same as one leg, for every attachment on it. |
| Customer exceeds `maxPrefixes` | The border closes that session. The leg shows the reason. |
| Provider unavailable | Nothing changes on the routers. The manager keeps the last reported state, records the error, and retries on later passes. |
| Core unavailable | Nothing changes on the routers or the DPUs. New attachments and deletions wait. |
| A DPU of the VPC has an older agent | It never reports the import, so the attachment stays `Pending` and the status names the DPU. Upgrading the agent completes it. |
| A DPU of the VPC stops reporting | Creation stays `Pending`, and a deletion keeps the VNI reserved until the DPU reports, as a deleting peering is kept today. |

### 3.10 Validation on Hardware

Each check belongs to the milestone that introduces the behavior and must pass on a border pair and DPUs before that milestone merges:

- **V1.** A border VRF with its own L3 VNI exchanges type-5 routes with prod's VRF in both directions, using only the two route targets of section 3.3. Repeated on a site with `site_global_vpc_vni`, where route targets still come from each VPC's allocated VNI.
- **V2.** `analytics`, peered with prod, does not learn the office's prefixes, and the office does not learn `analytics`' prefixes.
- **V3.** The customer sees only prod's aggregates, and EVPN carries neither the link /31 nor the aggregate.
- **V4.** A prefix outside the accepted list is dropped, and announcing more than `maxPrefixes` closes the session.
- **V5.** Taking one leg down moves traffic to the other within the BFD time.
- **V6.** After deletion, the VNI is allocated to a new attachment for another VPC, and the old VPC's DPUs do not learn the new attachment's routes.

### 3.11 API Surface

```protobuf
message InterconnectPort {
  common.UUID id = 1;
  string name = 2;
  string tenant_organization_id = 3;
  string provider = 4;
  repeated InterconnectLeg legs = 5;        // border device and interface, opaque to NICo
  VlanRange vlan_range = 6;
  repeated uint32 allowed_peer_asns = 7;
  repeated string allowed_prefixes = 8;
  Metadata metadata = 9;
  string version = 10;
  InterconnectPortStatus status = 11;       // per leg link state, border ASN
}

message InterconnectAttachment {
  common.UUID id = 1;
  common.UUID interconnect_port_id = 2;
  common.VpcId vpc_id = 3;
  uint32 vlan = 4;
  uint32 peer_asn = 5;
  repeated string remote_prefixes = 6;
  uint32 max_prefixes = 7;
  bool bfd = 8;
  Metadata metadata = 9;
  string version = 10;
  InterconnectAttachmentStatus status = 11; // state, DPUs applied, per leg link and BGP, advertised prefixes
}
```

- RPCs: `CreateInterconnectPort`, `FindInterconnectPortIds`, `FindInterconnectPortsByIds`, `UpdateInterconnectPort`, `DeleteInterconnectPort`, and the same five for `InterconnectAttachment`. The create and update requests carry `session_key`, and no response does. Each RPC gets an `internal_rbac_rules.rs` entry for `ForgeAdminCLI` and `SiteAgent`, like the network security group RPCs.
- The provider service, `interconnect_provider.v1alpha1`: the calls of section 3.7, over mTLS.
- REST: `/v2/org/{org}/nico/interconnect-port` for provider admins, with read access for the assigned tenant, and `/v2/org/{org}/nico/interconnect-attachment` for tenant admins.
- admin-cli: `interconnect-port create|show|update|delete` and `interconnect-attachment create|show|update|delete`.

### 3.12 Compatibility and Migration

The migrations add the two tables. The two resource pools and the provider are optional configuration. The new network config fields and the observation are optional, so older agents ignore them and attachments on their VPCs stay `Pending`, which is what the tenant should see. Existing VPCs, peerings and routing profiles are not touched, and a VRF without an attachment renders exactly as before.

A site that wired interconnects by hand can recreate them as attachments. Open question 5 asks whether an import path for existing border VRFs is worth building.

### 3.13 Implementation Milestones

Each step is its own pull request, touches at most two of the review domains in `AGENTS.md`, and leaves the tree working with no interconnect provider configured.

1. This document.
2. The contract: protobuf, trait, in-memory provider and conformance suite, including generation fencing.
3. Schema: port and attachment tables.
4. Core: `InterconnectPort`, RPCs, RBAC and admin-cli.
5. Core: `InterconnectAttachment`, vetting, pools, RPCs, RBAC and admin-cli.
6. Core: the network config fields and the attachment controller that gates readiness and release.
7. Agent: import composition and the observation. Checks V1, V2, V6.
8. Core: the interconnect manager, with provider object state and garbage collection. Checks V3, V4, V5.
9. REST: ports for provider admins, attachments for tenant admins, status per leg.

## 4. Technical Considerations

### 4.1 Security

- **A tenant reaches another tenant's VPC through an attachment.** Route targets are never tenant input. The tenant names a VPC and a port, and NICo derives every target from VNIs it allocated, checks that the port and the VPC belong to the caller's organization, and imports the attachment target only into that VPC. Literal route targets in profiles, site configuration and VPC overrides can't name an attachment VNI (section 3.3).
- **A customer announces addresses it does not own, or addresses inside the site.** The operator sets the vetted ASNs and prefixes on the port after an out-of-band ownership check, and a tenant can only narrow them. Core refuses prefixes that overlap the fabric, the VPC or its peers, and the border filters to exactly the accepted list.
- **A customer router turns into a transit path.** The border advertises only the VPC's aggregates and exports only under the attachment target. Peers never import that target, and DPUs do not re-advertise EVPN routes.
- **The session is hijacked or flooded with routes.** Sessions run with `ttl-security hops 1`, a per-attachment key and `maxPrefixes`. The key is write-only: set by the tenant, passed to the provider in the `Ensure` call, stored by NICo with its other credentials, and never returned.
- **A stale import or VRF after deletion.** VNIs and link addresses are released only after the provider and every DPU confirm removal, and generation fencing stops a stale worker from recreating a deleted VRF, so a VNI is never shared by two live attachments.
- **Border credentials.** NICo authenticates to the provider with mTLS, and the border credentials stay with the provider.

### 4.2 Observability

Per attachment: state, DPUs expected and DPUs that report the import, and per leg configured, BGP state, uptime, prefixes received and accepted, and the provider's message. Per provider: pass duration, calls and writes per pass (zero writes at steady state), errors by status code, and attachments not ready.

### 4.3 Scale

Attachments are bounded by the VRFs a border pair can hold and by the `interconnect-vni` pool. Each attachment adds one import to the DPUs of one VPC and a handful of EVPN routes. No other VPC and no DPU outside the VPC sees any change. Creating or deleting an attachment advances the network config of the VPC's hosts once, as a peering change does.

### 4.4 Acceptance Criteria

1. A provider admin creates a port with vetted ASNs and prefixes, and only the assigned organization can attach to it.
2. A tenant creates an attachment, the provider configures both border routers, every DPU of the VPC reports the import, and the attachment reaches `Ready` with per-leg BGP state shown.
3. Instances in the VPC reach the customer's prefixes and the customer reaches the instances, through either border router.
4. A peered VPC does not learn the customer's prefixes, and the customer does not learn the peer's.
5. Prefixes outside the accepted list, a default route, or more than `maxPrefixes` from the customer are dropped or close the session, as configured.
6. Taking one leg down keeps traffic flowing on the other, and the leg's state shows it.
7. Deleting the attachment removes it from both routers and from the DPUs, and its VNI is reused only after both report it gone.
8. A VPC on a DPU with an older agent shows the attachment `Pending` and names the DPU.
9. The conformance suite passes against the in-memory provider, and existing FNN tests pass unchanged.

## 5. Alternatives Considered

**Keep wiring interconnects by hand.** It works today, but NICo cannot vet prefixes, show state, or clean up, and the route targets are a manual plan with no protection against reuse.

**Export the customer's routes under the VPC's native route target.** No new import on the DPUs, but every VPC peered with this one imports that target, so the customer's routes would leak to all of them and peering would become transitive.

**Use a routing profile per attachment.** Profiles already carry route-target imports, so no new DPU field would be needed. But profiles are site configuration that operators define, a profile per attachment would mean a configuration change for every tenant request, and the overlap and release rules would have to be rebuilt around them.

**Terminate the session on a DPU.** NICo already configures DPUs, but a customer session would then depend on one host's DPU, its capacity and its lifecycle, and a DPU in front of a tenant's host would carry another tenant's routing. The border pair already holds the VRFs that bring outside routes into VPCs.

**NICo configures the border routers directly.** One component fewer, but NICo would carry vendor drivers and switch credentials for border devices it does not otherwise manage. The provider contract keeps that with the network team, the same split [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) proposes for tenant fabrics.

**One shared interconnect VRF for all tenants.** Fewer VRFs on the border, but tenants' address spaces overlap and a shared table cannot keep them apart.

## 6. Relationship to Other Work

- **[#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988).** The tracking issue for VPC edge services. This document covers its interconnect item.
- **VPC public IPs and internet egress, VPC load balancing.** The other edge services from [#8988](https://github.com/dsx-ai-factory/infra-controller/issues/8988), in sibling design documents. This one depends on neither, and the public IP design doesn't depend on this one. The load-balancer design's optional NAT gateway imports its gateway route target through this design's `edge_import_vnis` and observation (section 3.4), so the gateway needs those two pieces.
- **[#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) (External VPC providers).** Same provider shape and the same contract rules. Attachments can become one more object kind in that contract.
- **VPC peering.** Unchanged and kept non-transitive by the separate attachment target. Its deletion controller is the model for attachment teardown.
- **Tenant prefix overlap.** Attachment prefixes join its receiver checks, and an attachment counts as an additional route target for its admission rules.
- **Service-VPC slots.** Service interfaces get the same import as host interfaces, and the DPU report follows the service-VPC observation contract.
- **Routing profiles.** Attachments do not change profiles. A site restricts which profiles may have attachments.
- **[#982](https://github.com/dsx-ai-factory/infra-controller/issues/982) (modular SDN).** The border side sits behind a provider, so a site can realize it with whatever manages its border.

## 7. Open Questions

1. **Contract home.** A separate `interconnect_provider` contract, or one more object kind in the [#9840](https://github.com/dsx-ai-factory/infra-controller/pull/9840) contract once it lands?
2. **Port ownership.** Ports assigned to one tenant only, or ports that carry several tenants' VLANs (hosted connections) in a later version?
3. **Customer default route.** Should an attachment be able to give the VPC a default route toward the customer, for sites that backhaul internet through the customer's network?
4. **IPv6.** Dual-stack attachments once FNN VPCs carry IPv6 prefixes.
5. **Existing hand-built interconnects.** Is an import path for border VRFs that already exist worth building, or is recreating them enough?
6. **Link addressing.** Provider pool by default, or let the tenant choose the /31s to match the customer's plan?
7. **Duplicate tenant prefixes.** The attachment target is imported by one VPC only, so it should not weaken isolation between VPCs that reuse a prefix. Is it worth qualifying attachments for the tenant prefix overlap rules in v1, or later?
