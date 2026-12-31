# External VPC Providers

## Software Design Document

Statements about current behavior describe `main` at commit `aafad9407ad230281441dbae6ccc7cea4067ecb6`.

Requirement: [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843).

## Summary

NICo realizes ETV and FNN VPCs itself, on the DPU in front of each host. `Flat` lets someone else build the network, but NICo gives that someone no contract: nothing tells them when a VPC, segment or interface must exist, which addresses to hand out, or when the host is safe to hand to the next tenant. [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843) asks for a VPC type whose realization NICo delegates to a provider through a contract.

- **Type.** A new `External` VPC virtualization type, with an `External` segment type and a list of External interfaces on the instance's network config next to `interfaces`. It covers host NICs that aren't behind a DPU in DPU mode (sections 3.2 to 3.4).
- **Provider binding.** Providers are named entries in the Core configuration, and each External VPC names one in `network_provider` for its whole life. The expected machine declares which provider's fabric each interface is cabled to, and allocation refuses a segment of any other provider (sections 3.1, 3.2 and 3.4).
- **Contract.** A versioned gRPC service with an equivalent Rust trait: `GetCapabilities` plus declarative `Ensure`, `Delete`, `Get` and `List` calls for VPCs, segments and endpoints. The provider chooses prefixes, gateways and attachment addresses, and NICo records them and answers the host's DHCP with them (sections 3.5, 3.7 and 3.8).
- **Reconcile loop.** One loop per provider is the only code that calls it, working queued changes every `queue_interval` and sweeping for drift and leftovers every `sweep_interval`. State controllers wait on what the loop records, and every `Ensure` and `Delete` carries a generation that only grows (section 3.9).
- **Safety rules and conformance.** The contract's seven invariants include idempotent calls, ordering by generation, honest reporting and removals first, and a conformance suite checks invariants 3 to 6 against any provider (sections 3.6 and 3.12). A tenant OS boots only after the host's External endpoints are `READY`, and release reboots the host only after every External endpoint is observed `READY` with no attachments (section 3.10).
- **What stays NICo's.** NICo stays authoritative for tenant objects, ownership, authorization, desired configuration and lifecycle, and keeps serving DHCP, PXE and metadata to External hosts. ETV, FNN and `Flat` are unchanged, and with no providers configured, External VPCs are refused and nothing else changes (sections 1.1 and 3.8).

## 1. Introduction

NICo's built-in VPC types tie the tenant network lifecycle to NICo's own implementations. ETV and FNN are realized on the DPU in front of each host. `Flat` lets someone else build the network, but NICo gives that someone no contract: nothing tells them when a VPC or segment needs to exist, when an instance interface should join it, which addresses to hand out, or when it is safe to give the host to the next tenant.

[#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843) asks for an External VPC type whose realization is delegated to a provider. NICo stays authoritative for tenant objects, ownership, authorization, desired configuration and lifecycle. The provider owns how the network is realized on its fabric, which port an interface maps to, and the addresses it allocates. This document is the design for that, organized so each part of [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843) maps to a section.

### 1.1 Purpose

One design that NICo maintainers, fabric-controller vendors and site operators can build against:

1. An `External` VPC virtualization type, with each External VPC bound to one named provider for its whole life.
2. A versioned provider contract, as a Rust trait and an equivalent gRPC service, covering VPCs, segments and endpoints.
3. One reconcile loop per provider in NICo, which is the only code that calls a provider.
4. Safety rules in the contract, checked by a conformance suite that any provider can run.

Everything is additive. With no providers configured, External VPCs are refused and nothing else changes.

### 1.2 Definitions

- **External VPC.** A VPC of the `External` virtualization type. NICo's configuration also calls FNN routing profiles with `internal = false` external. That is a different thing (section 3.2).
- **Provider.** An external system that realizes External VPCs on a fabric: a vendor fabric manager, an SDN controller, or an in-house tool.
- **Provider agent.** The service that implements the contract for one provider. It is run by the network operator, next to the fabric, and holds all fabric credentials.
- **Endpoint.** One network interface of one host, identified by a host reference and the interface's logical name. It exists from the time the host is ingested with a provider declared for that interface until the host leaves the site, and is attached to zero or more segments.
- **Attachment.** One segment an endpoint is on. Each attachment carries the addresses the provider allocated for it, and optionally an 802.1q tag.
- **Handle.** The provider's opaque identifier for an object or an allocation. NICo stores it and sends it back, and never parses it.
- **Generation.** A number NICo raises each time it changes an object's desired spec. Every `Ensure` and `Delete` carries it, and the provider refuses a call older than one it already accepted. It never goes back for an object id, even when NICo loses the object's row (section 3.9).
- **Capability.** A feature the provider declares through `GetCapabilities`. NICo relies only on declared capabilities and refuses tenant requests that need anything else.

### 1.3 Scope

In scope for v1, following [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843):

- Switch-managed Ethernet fabrics, with bridged and routed tenant segments, including Spectrum-X switches carrying RoCE storage traffic.
- Host NICs that aren't behind a DPU in DPU mode: every data NIC of a host without one or with its DPU in NIC mode, and the other NICs of a host whose DPU is in DPU mode.
- IPv4, IPv6, delegated prefixes and same-provider peering, each where the provider declares it.

Out of scope for v1, as in [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843): DPU eSwitch realization and VF/SF allocation, InfiniBand partitions, NVLink partitions, and portable security-group or ACL enforcement. Vendor adapters live outside this repository. Underlay configuration (routing, MLAG, switch provisioning, NOS upgrades) stays with the network operator.

Three parts of [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843) aren't in v1: overlapping addresses with translation between peers (section 3.7), one-way peering (section 3.2), and isolation of Spectrum-X east-west traffic on the backend switches (below and open question 10).

External VPCs carry the traffic NICo's VPCs carry today: north-south, and storage on its own segment. Spectrum-X east-west traffic between GPUs stays with SPX partitions, a separate object with its own VNI pool. NICo enforces an SPX partition at the host today, in one of two places. One is the SuperNIC's DPA, which NICo hands the VNI over MQTT. The other, on a host whose DPU runs Astra, is Weave on the DPU, with XPlane beside it for the planes. A host can have both, External segments on its north-south NICs and SPX attachments on its SuperNICs.

A host without a DPU in DPU mode has no Weave or XPlane. Where its SuperNICs don't take the partition through their DPA either, the isolation has to happen on the Spectrum-X backend switches, on every plane and rail the host is cabled to. InfiniBand already works this way: NICo allocates a PKey when a partition is created, and the InfiniBand fabric monitor binds the hosts' ports to it through UFM, which applies the partition from the fabric side, without software on the host. Doing the same for SPX partitions through a fabric manager is follow-up work and isn't in v1 (open question 10).

v1 follows [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843): the provider is authoritative for how an External VPC is realized, for its VNIs and for its addresses. Another model keeps NICo authoritative. The VPC stays an FNN VPC with NICo's VNI, route targets, prefixes and addresses, and a provider is handed those values to extend the VPC to hosts without a DPU in DPU mode, for example by creating the VPC's VRF on a leaf and putting a port into it, while NICo serves the host's DHCP through the switch's relay. [#8864](https://github.com/dsx-ai-factory/infra-controller/issues/8864) asks for the read side of it. That model isn't in v1, and the parts of this design that don't depend on who chooses the values stay free of that assumption so it can reuse them: the provider declared per interface, endpoints, generations, the queue and sweep, the release check and ownership. What changes is where the values come from. The VPC, segment and attachment specs would carry NICo's values, the provider would return status only, and the checks and records v1 keeps for provider allocations (sections 3.7 and 3.10) would have nothing to check. Open question 11 asks whether that's a mode of this contract or a separate one.

#### 1.3.1 Assumptions, Constraints, Dependencies

- NICo and the provider agree on how to name a host and its interfaces. NICo sends the machine id, the serial number, the interface's logical name and physical identifier from the expected machine, and its MAC. The provider maps those to its own ports.
- The expected machine declares a logical name for every interface used on an External VPC, and on a host without a DPU in DPU mode marks its boot interface `primary`. Both fields exist but are optional today, so NICo checks them when an instance is placed.
- The expected machine also declares, for each of those interfaces, the provider whose fabric it is cabled to (section 3.4).
- The operator configures the site's provisioning network at the provider. A port whose endpoint has no attachments goes on it when the endpoint asks for it, and on no network otherwise (section 3.4). The provider reports the endpoint `READY` only once the port is there. That's how a released host gets back to NICo to be cleaned. A port the provider has no endpoint for yet has to default to the provisioning network, or a new host is never discovered.
- Where a provider's fabric shares an EVPN control plane with NICo's FNN overlay, the provider's VNIs and route targets stay outside NICo's VNI pools: `vpc-vni`, `external-vpc-vni`, and `interconnect-vni` if [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320) adds it. The DPU agent renders an FNN VPC's route target as the site ASN and the VPC's VNI, so a provider VRF that reused such a VNI under the same ASN would exchange routes with that FNN VPC. External VPCs hold no VNI in NICo, so NICo can't check this and the operator has to.
- NICo and the agent authenticate each other with mTLS. NICo uses its existing workload identity, and the agent accepts only listed client identities.
- Hosts without a DPU in DPU mode still install through NICo over their External interfaces (DHCP, iPXE, Scout), so the provider must be able to relay DHCP to NICo and let hosts reach NICo's boot, metadata and API services. A host whose DPU is in DPU mode installs and boots through its DPU as today. Section 3.7 covers what that implies for addressing.

## 2. System Architecture

### 2.1 High-Level Architecture

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart TB
    user["Tenant or operator"]
    api["NICo API<br/>VPC, segment and instance handlers"]
    db[("Postgres<br/>with the provider object table")]
    mgr["External VPC manager<br/>one loop per provider"]
    ctl["State controllers<br/>segment and instance"]
    agent["Provider agent<br/>holds the fabric credentials"]
    fabric["Fabric controller and switches"]
    hosts["Hosts"]
    boot["NICo DHCP, PXE and metadata"]
    user -->|"existing NICo APIs"| api
    api -->|"desired state"| db
    db -->|"desired state"| mgr
    mgr -->|"reported state"| db
    db -->|"reported state"| ctl
    mgr -->|"network_provider.v1alpha1<br/>gRPC over mTLS"| agent
    agent --> fabric
    fabric --- hosts
    fabric -->|"DHCP relay"| boot
```

Tenants and operators use the existing NICo APIs. The VPC, segment and instance handlers write desired state as they do today. The External VPC manager reads it, calls the provider, and writes what the provider reports into NICo. The state controllers never call a provider. They wait on what the manager recorded, the same way instance readiness waits on DPU and InfiniBand state today.

### 2.2 Component Breakdown

- **`network-provider-api`**: the protobuf contract, `network_provider.v1alpha1`.
- **`network-provider`**: the `NetworkProvider` trait, the gRPC client and server, an in-memory provider, the conformance suite, and a reference agent binary that serves the in-memory provider over the contract, for development, CI and adapter authors.
- **External VPC manager**: a new crate started from `api-core`, in the shape of the InfiniBand and NVLink monitors.
- **Core changes**: the `External` VPC type, the External segment type, endpoint naming and the External interfaces at allocation on hosts with and without a DPU in DPU mode, readiness, the release check with its power-off path, the force-delete rule with re-ingestion after a power-off, and the DHCP branch described in section 3.

### 2.3 Worked Example

Host h-17 has no DPU in DPU mode, and its expected machine declares one interface, `data0`, marked `primary`, with `fabric-a` as its provider. The operator adds the `fabric-a` entry of section 3.1 to the Core configuration, and the manager's `GetCapabilities` call at startup records that `fabric-a` declares, among others, `ipv4`, `bridged_segments` and `dhcp_relay`. When h-17 is ingested, the manager ensures the `data0` endpoint with no attachments and `idle` set to `PROVISIONING`. The calls of one tenancy on h-17, in order:

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant T as Tenant org-a
    participant C as NICo Core
    participant M as External VPC<br/>manager
    participant A as Provider agent<br/>fabric-a
    M->>A: GetCapabilities
    A-->>M: ipv4, bridged_segments,<br/>dhcp_relay
    Note over C: h-17 ingested
    M->>A: EnsureEndpoint(data0,<br/>[], PROVISIONING)
    A-->>M: READY, no attachments
    T->>C: CreateVpc(External,<br/>fabric-a)
    M->>A: EnsureVpc(prod)
    A-->>M: READY
    T->>C: CreateSegment(app,<br/>bridged, IPv4, /24)
    M->>A: EnsureSegment(app)
    A-->>M: READY, 10.20.0.0/24,<br/>gateway 10.20.0.1
    T->>C: instance on h-17,<br/>data0 on app, untagged
    Note over C: use_admin_network<br/>cleared
    M->>A: EnsureEndpoint(data0,<br/>[app])
    A-->>M: PENDING
    M->>A: GetEndpoint(data0)
    A-->>M: READY: 10.20.0.12/24,<br/>gateway 10.20.0.1, handle
    Note over C: WaitingForNetworkConfig<br/>clears, tenant OS installs
    T->>C: instance deleted
    Note over C: Scout reports over app,<br/>SwitchToAdminNetwork
    M->>A: EnsureEndpoint(data0,<br/>[], PROVISIONING)
    A-->>M: READY, no attachments
    Note over C: WaitingForNetworkReconfig<br/>clears, host reboots
```

Tenant org-a creates External VPC `prod` with `network_provider` set to `fabric-a`, then segment `app`, bridged, IPv4, with prefix length 24. NICo never allocates from an External segment, so every address here is the provider's (section 3.7). The manager sends `EnsureVpc`, then `EnsureSegment` with `dhcp_relay` set to NICo's DHCP servers and `service_prefixes` to NICo's boot, metadata and API services (section 3.8). `fabric-a` reports the segment `READY` with prefix 10.20.0.0/24 and gateway 10.20.0.1, the manager writes them to `network_prefixes`, and the segment goes from `Provisioning` to `Ready`.

Tenant org-a then creates an instance on h-17 with an empty `interfaces` and one External entry, `data0` on `app`, untagged. Allocation checks that the expected machine maps `data0` to `fabric-a`, that the `primary` interface is on an External segment untagged and that the config has no `auto`, then records the entry as pending. When `WaitingForNetworkSegmentToBeReady` clears `use_admin_network` at its end, the endpoint is wanted with the `app` attachment, and the manager sends `EnsureEndpoint` with it at a new generation. `fabric-a` answers `PENDING`, and a later `GetEndpoint` returns `READY` at that generation with address 10.20.0.12, prefix length 24, gateway 10.20.0.1 and an allocation handle.

NICo checks that 10.20.0.12 lies inside 10.20.0.0/24, records it on the External entry and in `instance_addresses`, and `WaitingForNetworkConfig` clears. The host reboots to install the tenant OS, its DHCP request reaches NICo through the segment's relay, and NICo answers with the provider's allocation for that MAC and relay. The tenant OS boots only once `data0` is on `app`, and the instance then goes on to ready as any instance does.

When tenant org-a deletes the instance, the endpoint keeps the `app` attachment through `BootingWithDiscoveryImage`, so the host reboots into Scout on `app` and Scout reports to Core over it. Before that restart NICo checks that the `primary` endpoint is still `READY` with the `app` attachment, and if it had lost it, NICo would power the host off first (section 3.10). `SwitchToAdminNetwork` then sets `use_admin_network`, and the manager sends `EnsureEndpoint` with an empty list and `idle` set to `PROVISIONING` at a new generation. `fabric-a` removes the attachment, releases 10.20.0.12 and reports `READY` with no attachments once the port is on the provisioning network, so `WaitingForNetworkReconfig` clears, the host reboots there, and the instance is deleted with its allocations.

The next tenant on h-17 gets a new attachment and a new allocation at a higher generation, and a late call left over from org-a's tenancy is refused with `ABORTED` (section 3.6). If org-a then deletes `app` and `prod`, the manager sends `DeleteSegment` and `DeleteVpc` and removes each row once `fabric-a` stops listing it, as the last figure in section 3.10 shows.

## 3. Detailed Design

### 3.1 Providers

Providers are named entries in the Core configuration:

```toml
[external_vpc_providers.fabric-a]
endpoint = "https://fabric-a-agent.example:7443"
ca_file = "/etc/nico/providers/fabric-a/ca.pem"
client_cert_file = "/var/run/spiffe/svid.pem"
client_key_file = "/var/run/spiffe/svid.key"
timeout = "30s"
```

Each entry carries the agent's address, the CA that signs it, NICo's client certificate and a call deadline. Credentials for the fabric itself stay in the agent. A site can configure several providers, and different VPCs can use different ones. v1 defines providers in configuration only. An API object is possible later (open question 1).

Core refuses to start if a provider named by a live External VPC, or holding rows in the provider object table, is missing from the configuration. Otherwise renaming an entry would hand its loop an empty desired state, and the loop would delete everything that provider holds.

The agent scopes what it holds to the client identity that created it, so two NICo sites, or staging and production, can share one agent without seeing each other's objects.

### 3.2 External VPCs

`VpcVirtualizationType` gains `External` (`external`, `EXTERNAL = 7` in `forge.proto`, after `FLAT = 6`). It comes with a new data plane kind, `ProviderManaged`, which maps to the `Nic` fabric interface type the way `OperatorManaged` does for `Flat`. Creating an External VPC requires a `network_provider` naming a configured provider. Other types refuse the field. The name comes from [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843). NICo already uses the word for other things. An FNN VPC on a routing profile with `internal = false` is on an external profile and takes its VNI from `external-vpc-vni`, and `default_tenant_routing_profile_type` defaults to `EXTERNAL`, so most tenant FNN VPCs are on one. `external_api_url` and `external_pxe_url` are the addresses NICo gives hosts that can't resolve its internal names. None of these makes a VPC an External VPC. Here and in the API docs, an External VPC is a VPC of this virtualization type and nothing else. Open question 9 asks whether the type should take a name of its own.

- The provider is fixed for the VPC's life. Changing a VPC's type into or out of `External` is refused.
- Every VPC takes a VNI from a pool today. External VPCs skip that, and the provider decides how the VPC is realized.
- v1 refuses network security groups on External VPCs and their instances. Otherwise a tenant could set rules nobody enforces (section 3.11).
- v1 also refuses the FNN edge services proposed in [#10320](https://github.com/dsx-ai-factory/infra-controller/pull/10320), [#10321](https://github.com/dsx-ai-factory/infra-controller/pull/10321) and [#10322](https://github.com/dsx-ai-factory/infra-controller/pull/10322) on External VPCs: interconnect attachments, public IPs and their bindings, load balancers and NAT gateways. They're rendered on the DPU, and an External VPC's edge would have to come from its provider, which the contract has no calls for yet.

Peering is allowed only between External VPCs of the same provider, and only when it declares `peering`. Peering with another provider's VPC or another type is refused at the API. The contract expresses peering as route imports: each VPC lists the VPCs whose routes it receives, so a peering can go one way or both.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260}}}%%
flowchart LR
    dev["VPC dev<br/>import_from: none"]
    shared["VPC shared<br/>import_from: prod, dev"]
    prod["VPC prod<br/>import_from: shared"]
    dev -->|"routes"| shared
    shared -->|"routes"| prod
    prod -->|"routes"| shared
```

NICo's peering object is a symmetric pair today, so v1 sends each peering as imports in both directions, like `shared` and `prod` above. A one-way peering, like `dev` to `shared`, needs a direction on NICo's peering API. That's open question 5.

Deleting a peering waits on the provider. For FNN, the peering controller holds a deleted peering in `WaitingForDpus` until the DPUs of every host that received routes through it acknowledge a config without it. External interfaces have no DPU in front of them, so nothing would acknowledge. An External peering is gone once both VPCs are observed `READY` at a generation whose `import_from` no longer lists the other. Until then NICo shows it as deleting, and because VPC deletion is refused while peerings exist, neither VPC can be deleted first.

### 3.3 Segments

The new segment type `External` is allowed only in External VPCs, and External VPCs allow only it. A tenant does not give prefixes at creation. The request says what to ask the provider for: bridged or routed, which address families, and an optional prefix length per family. NICo refuses families, modes or lengths the provider does not declare.

A bridged segment is one subnet with one gateway, and every attachment gets an address in it. A routed segment's prefix is a pool, and each attachment gets a point-to-point link of its own from it: a /31 for IPv4 and a /127 for IPv6, with the gateway on the lower address and the host on the upper one. That's the shape FNN gives a host behind a DPU, with the switch port where the DPU would be, so a host looks the same with or without a DPU.

Segments go from `Provisioning` to `Ready` unconditionally today. For External segments the segment controller waits until the manager has recorded the provider's prefixes, with a bridged segment's gateway, as ordinary `network_prefixes` rows, so DHCP, DNS and instance addressing keep using the keys they use today. A segment has no VLAN or VNI in NICo. Those are the provider's decisions and are not exposed in the tenant API, as [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843) requires.

After creation, only the DHCP relay targets and service prefixes may change. Prefixes, mode and families are fixed, so addresses already handed out stay valid.

### 3.4 Endpoints

An endpoint is one host interface. It is identified by a host reference, the machine id and serial number, and an interface reference: the logical name the expected machine declares, the physical interface identifier when one is declared, and the MAC. The logical name is stable across reboots, reinstalls and NIC renumbering, and it is the name [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843) asks NICo and the provider to agree on. The physical identifier is what cabling records use, so a provider can map from either.

The expected machine also declares which provider's fabric each of these interfaces is cabled to: a provider name on `ExpectedInterface`, next to `physical_ifname` and `logical_ifname`. It's declared inventory like the cabling identifier, and NICo doesn't discover it. Allocation refuses an External segment of any other provider, with an error that names the interface and both providers, before anything is sent to a provider. The machine API shows the mapping, so whoever picks the machine for an instance can filter on it, and allocation refuses a machine whose mapping doesn't fit.

Zero-DPU hosts accept only `auto` network configs today, attached to the host's own HostInband segments, and the instance address is the host's own. Hosts with DPUs list their interfaces, each on a segment of a VPC whose fabric interface type is `dpu`. External interfaces are a second list on the instance's network config, next to `interfaces`, so the function ids, device locators and DPU observations that `interfaces` is built around never see them. Each entry names an External segment and a logical interface of the expected machine, with the tagged flag and the delegated prefix lengths. The expected machine has to map that logical name to the segment's provider, and on a host whose DPU is in DPU mode the interface NICo discovered for it must not be one of the DPU's host-side functions, which carry an attached DPU machine id. An entry takes its addresses from the provider, and NICo records it as pending, with no NICo-allocated addresses. Network updates match entries by logical name and segment.

On a host without a DPU in DPU mode, `interfaces` is empty and every interface of the instance is External. Such a config has no `auto`: allocation takes a zero-DPU config without `auto` when it has External entries, and refuses `auto` together with them. Its boot interface, the one the expected machine marks `primary`, has to be on an External segment untagged, because that is how the host reaches NICo's DHCP, boot and metadata services during the tenancy, and how Scout reaches the API in release (section 3.8). On a host whose DPU is in DPU mode, `interfaces` lists the DPU interfaces as today and the External list can add the host's other NICs, a storage NIC for example. The DPU's network config is built from `interfaces` alone, and the provider never sees the DPU's interfaces. A logical name can appear once per segment, and two logical names can share one, so two storage NICs can sit on one storage segment. `interfaces` keeps today's rules, where a host with DPUs allocates only into `dpu` VPCs and a host without one only into `nic` VPCs. An instance with only External entries doesn't count as using operator-managed networking, which today means HostInband: its segments route to NICo's metadata service, so phone home and its retry work as they do on a DPU host. SPX attachments are not network interfaces, and none of this applies to them.

An endpoint can carry several attachments, one per segment, which is how one port carries several networks. An External entry binds to one segment, so one port on several segments is several entries with the same logical name, and the manager groups them into one endpoint. Whether an attachment is tagged is tenant intent, stored on each entry. Allocation refuses more than one untagged entry per logical name, and refuses a tagged one when the provider doesn't declare `tagged_attachments`. A tagged attachment carries an 802.1q tag the provider chooses and returns. An example, one endpoint on two segments of the same VPC, with what the provider returned:

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 300}}}%%
flowchart TB
    ep["Endpoint h-17/data0<br/>machine id and serial number<br/>logical name data0, physical identifier, MAC"]
    a1["Attachment to app, untagged<br/>10.20.0.12/24, gateway 10.20.0.1<br/>allocation handle"]
    a2["Attachment to storage<br/>802.1q tag 3012, chosen by the provider<br/>10.30.1.7/31 and 2001:db8:30::7/127<br/>gateways 10.30.1.6 and 2001:db8:30::6<br/>allocation handles<br/>delegated 2001:db8:30:100::/56"]
    sega["Segment app, bridged, IPv4<br/>provider chose 10.20.0.0/24<br/>gateway 10.20.0.1"]
    segb["Segment storage, routed, dual stack<br/>provider chose 10.30.0.0/22<br/>and 2001:db8:30::/64<br/>a /31 and a /127 link per attachment"]
    vpc["External VPC prod, tenant org-a<br/>provider fabric-a for its whole life"]
    ep --> a1
    ep --> a2
    a1 -->|"on"| sega
    a2 -->|"on"| segb
    sega -->|"in"| vpc
    segb -->|"in"| vpc
```

The endpoint id is stable per host interface. The manager ensures the endpoint, with no attachments, when the host is ingested, and it stays when the host moves between tenants. With no attachments, the endpoint's `idle` field says where the port goes. `PROVISIONING` asks for the provisioning network: the provider maps it to the network the operator configured, relays DHCP to NICo there, and reports `READY` once the port is on it and on no tenant segment. `NONE` asks for no network, and `READY` then means the port is on none. Endpoints follow the host's `use_admin_network` selection, which also decides whether its DPUs carry the admin or the tenant network. NICo clears it at the end of `WaitingForNetworkSegmentToBeReady`, and `SwitchToAdminNetwork` sets it, together with the host's DPA interfaces, after Scout has reported that the host left the tenant OS. While it is clear, an endpoint carries the instance's attachments for that interface, unless the host is in `ForceDeletion` or `Decommissioning` (below), and while it is set, an endpoint has none. Three paths set it without a Scout report, and section 3.10 covers each: host reset, machine force deletion, and a release whose boot interface has no working attachment, which powers the host off first. NICo asks for the provisioning network on a host without a DPU in DPU mode while the selection is set, because that host installs over its External interfaces. Everywhere else it asks for none: on an interface the instance doesn't list, on every External interface of a host whose DPU is in DPU mode, which installs and boots through its DPU, and on a force-deleted host until it has been powered off. Before ingestion there is no endpoint yet, and a new host's ports sit on the provisioning network by the provider's default (section 1.3.1). So isolating a host is an `EnsureEndpoint` with an empty list, and NICo observes the result as it observes any attachment. NICo keeps serving DHCP, PXE and metadata on the provisioning network as it does today.

An interface has an endpoint at one provider at a time, the one its expected machine declares. A switch port is cabled to one fabric, so an endpoint changes provider only when the interface is recabled, or when two providers manage the same ports and the operator moves it between them. Either way the operator changes the interface's provider in the expected machine, and NICo accepts that only while the endpoint has no attachments. The manager of the old provider then sends `DeleteEndpoint` at a new generation, above the one that isolated the host, and retries at that same generation. The new provider's manager doesn't ensure the endpoint until that delete is observed. Release already isolated the host, so the delete only removes an empty endpoint. Generations order calls within one provider, and the handoff orders the two: the new provider gets no call before the old one confirms the delete, and the old one keeps the deleted generation (invariant 3), so a late `EnsureEndpoint` from a stalled pass, which can only carry the isolation generation or an older one, is refused there. The generation belongs to the endpoint and keeps growing across providers. The new provider's first call is above the delete, so an endpoint that later returns to a provider is above anything that provider kept.

Apart from this, `DeleteEndpoint` is for a host that leaves the site, which NICo has three ways to do. `DecommissionManagedHost` and `AdminForceDeleteMachine` make the host's endpoints unwanted when the host enters `Decommissioning` or `ForceDeletion`, and section 3.10 covers what force deletion waits for. `DeleteExpectedMachine` removes the declaration the endpoint rests on. It is refused while an endpoint of that machine has attachments, and otherwise the endpoints are deleted.

### 3.5 Provider Contract

The contract is a gRPC service with an equivalent Rust trait. NICo calls the trait, and the gRPC client implements it, so the in-memory provider and a remote agent are interchangeable in tests.

The calls are declarative. `Ensure` converges an object to the full spec NICo sends, `Delete` removes it, and `Get` and `List` report what is realized. Every `Ensure` and `Delete` carries the object's generation and a NICo request id. `List` calls are paged. The sweep works from `List`, and queued changes read single objects with `Get` (section 3.9). The manager calls `GetCapabilities` at startup and at the start of each sweep, and won't talk to a provider on a different major contract version. The calls, and the capabilities a provider can declare:

```mermaid
classDiagram
    direction TB
    class NetworkProvider {
        <<service>>
        GetCapabilities() Capabilities
        EnsureVpc(VpcSpec, generation, request_id) Vpc
        DeleteVpc(nico_vpc_id, handle?, generation, request_id)
        GetVpc(nico_vpc_id, handle?) Vpc
        ListVpcs(page_token) Vpc[]
        EnsureSegment(SegmentSpec, generation, request_id) Segment
        DeleteSegment(nico_segment_id, handle?, generation, request_id)
        GetSegment(nico_segment_id, handle?) Segment
        ListSegments(nico_vpc_id?, page_token) Segment[]
        EnsureEndpoint(EndpointSpec, generation, request_id) Endpoint
        DeleteEndpoint(nico_endpoint_id, handle?, generation, request_id)
        GetEndpoint(nico_endpoint_id, handle?) Endpoint
        ListEndpoints(nico_segment_id?, page_token) Endpoint[]
    }
    class Capabilities {
        string contract_version
        string adapter
        bool ipv4
        bool ipv6
        bool bridged_segments
        bool routed_segments
        bool tagged_attachments
        bool delegated_prefixes
        bool overlapping_addresses
        bool peering
        bool dhcp_relay
    }
    NetworkProvider --> Capabilities
```

Each `List` response also carries a `next_page_token`. VPC and segment messages, with what NICo sends drawn above what the provider returns:

```mermaid
classDiagram
    direction TB
    class VpcSpec {
        string nico_vpc_id
        string tenant
        string name
        repeated string import_from
    }
    class Vpc {
        string nico_vpc_id
        string handle
        ObjectStatus status
    }
    class SegmentSpec {
        string nico_segment_id
        string nico_vpc_id
        SegmentMode mode: BRIDGED or ROUTED
        bool ipv4
        bool ipv6
        optional uint32 ipv4_prefix_length
        optional uint32 ipv6_prefix_length
        repeated string dhcp_relay
        repeated string service_prefixes
    }
    class Segment {
        string nico_segment_id
        string nico_vpc_id
        string handle
        ObjectStatus status
        repeated SegmentPrefix prefixes
    }
    class SegmentPrefix {
        string prefix
        optional string gateway
    }
    class ObjectStatus {
        State state: PENDING, READY or ERROR
        uint64 observed_generation
        string message
    }
    VpcSpec ..> Vpc : EnsureVpc
    SegmentSpec ..> Segment : EnsureSegment
    Segment *-- SegmentPrefix
    Vpc *-- ObjectStatus
    Segment *-- ObjectStatus
```

`tenant` and `name` are for the provider's own naming and logs. They aren't a key: a deleted VPC can still be on its way out at the provider when the tenant creates another with the same name (section 3.10), so a provider keys its objects by `nico_vpc_id`. `import_from` must be empty unless the provider declares `peering`, and `dhcp_relay` must be empty unless it declares `dhcp_relay`. A segment returns one prefix per allocated family once it is ready. On a bridged segment the prefix carries the segment's gateway. On a routed segment it is the pool the links come from and carries none. The endpoint NICo sends:

```mermaid
classDiagram
    direction LR
    class EndpointSpec {
        string nico_endpoint_id
        HostRef host
        InterfaceRef interface
        repeated AttachmentSpec attachments
        IdleNetwork idle
    }
    class HostRef {
        string nico_machine_id
        string serial_number
    }
    class InterfaceRef {
        string name
        optional string physical_name
        string mac_address
    }
    class AttachmentSpec {
        string nico_segment_id
        bool tagged
        optional uint32 ipv4_delegated_prefix_length
        optional uint32 ipv6_delegated_prefix_length
    }
    EndpointSpec *-- HostRef
    EndpointSpec *-- InterfaceRef
    EndpointSpec *-- AttachmentSpec
```

`EnsureEndpoint` converges the attachments to exactly this list. `idle` says where the port goes while the list is empty: `PROVISIONING` puts it on the operator's provisioning network, and `NONE` on no network, with the port shut or in an empty VLAN as the provider chooses. Every provider supports both. Changing `tagged` or a delegated prefix length replaces the attachment, as if it were removed and added in one call. The endpoint the provider returns:

```mermaid
classDiagram
    direction TB
    class Endpoint {
        string nico_endpoint_id
        string handle
        ObjectStatus status
        repeated Attachment attachments
    }
    class Attachment {
        string nico_segment_id
        ObjectStatus status
        optional uint32 vlan
        repeated Allocation addresses
        repeated string delegated_prefixes
    }
    class Allocation {
        string address
        uint32 prefix_length
        string gateway
        string handle
    }
    Endpoint *-- Attachment
    Attachment *-- Allocation
```

An endpoint is `READY` when every attachment in its spec is realized and every removed one is gone from the fabric, and, with no attachments, when the port is where `idle` says. `vlan` is unset for the untagged attachment, and `addresses` has one allocation per family. On a bridged segment an allocation has the segment's prefix length and gateway. On a routed segment it is the attachment's link: `prefix_length` is 31 or 127, `gateway` is the link's lower address and `address` its upper one.

A call that needs an undeclared capability is answered `UNIMPLEMENTED`. The manager records each provider's capabilities, and NICo's API checks tenant requests against that record, so the tenant sees the refusal first.

Errors use standard status codes:

- `NOT_FOUND` for a missing parent, or a `Get` of an unknown object.
- `FAILED_PRECONDITION` for an endpoint the provider cannot map, or for deleting a VPC with segments or a segment with endpoints.
- `INVALID_ARGUMENT` for malformed intent or a change to a fixed field.
- `ABORTED` means the call's generation is older than one the provider already accepted for that object. NICo just drops it, since something newer is already in place.
- `PERMISSION_DENIED` for a client identity the agent does not accept.
- `RESOURCE_EXHAUSTED` for no prefix, address or tag left, and `UNAVAILABLE` for a controller or agent failure. NICo retries both on later passes.

Each object reports one of three states, with the generation it last realized:

```mermaid
stateDiagram-v2
    direction TB
    [*] --> PENDING: Ensure accepted
    PENDING --> READY: realized on the fabric
    PENDING --> ERROR: provider gave up
    READY --> PENDING: Ensure with a new generation
    ERROR --> PENDING: next Ensure
    READY --> [*]: Delete
    PENDING --> [*]: Delete supersedes it
    ERROR --> [*]: Delete
```

Push events are not part of v1. A provider that takes minutes to deploy reports the object as `PENDING` and finishes on a later call.

### 3.6 Contract Invariants

[#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843) asks for idempotency, retries and observation of applied state. These are the rules that make that hold for every provider.

1. **Idempotent.** Every mutating call can be repeated with the same generation and gets the same result, and a call that finds the object converged makes no downstream writes.
2. **Ownership.** The provider owns the objects it creates for one NICo client identity and nothing else, so listing and garbage collection never touch objects that other tools or other NICo sites created.
3. **Ordered by generation.** Calls for one object take effect in generation order. A call older than one already accepted is refused with `ABORTED` and never takes effect, and a newer call supersedes an older one that has not finished. The provider keeps the last accepted generation of a deleted object, so a late, older `Ensure` can't bring it back. NICo never sends an id a lower generation than it sent before (section 3.9), so remembering an id and a number is enough.
4. **Honest reporting.** `Get` and `List` report what is realized on the fabric. An object that was recorded but failed to deploy is reported as not ready. `READY` with `observed_generation` N means every field of spec N is realized, including route imports, relay targets, service prefixes and an endpoint's `idle` network. Many controllers write their own database first and deploy afterwards, and if the listing reported the database, NICo would never retry the failed deploy.
5. **Stable allocations.** An attachment keeps its addresses and allocation handle from creation until it is removed. Repeating `EnsureEndpoint` never allocates again, and removing an attachment releases its allocations.
6. **Removals first.** When one `EnsureEndpoint` removes some attachments and adds others, the removals take effect first, and removing attachments is never refused.
7. **Audit.** Every downstream change is tagged with the NICo request id that caused it.

Invariant 3 is the one release depends on. NICo's work lock is a lease, and once it expires a stalled pass can still send a call. If the provider went by arrival order, that call could land after a newer one, say an attach after the release that isolated the port. With generations it gets refused:

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant M1 as Manager,<br/>stalled pass
    participant M2 as Manager,<br/>next pass
    participant A as Provider<br/>agent
    participant F as Fabric
    M1->>A: EnsureEndpoint([app]),<br/>generation 4
    A->>F: attach queued,<br/>slow deploy
    Note over M1: lease expires
    M2->>A: EnsureEndpoint([]),<br/>generation 5
    A->>F: queued attach dropped
    A-->>M2: READY at 5,<br/>no attachments
    M1->>A: EnsureEndpoint([app]),<br/>generation 4, retried
    A-->>M1: ABORTED
```

The conformance suite checks invariants 3 to 6 through the contract, and the part of invariant 2 the contract can see: with two client identities, `List`, `Get` and `Delete` called as the second never show or touch the first's objects. Invariants 1 and 7, and the rest of 2, are about downstream writes, which the contract can't see, so each provider has to test them itself.

### 3.7 Delegated IPAM

For External VPCs, the provider's allocations are authoritative. A segment's prefixes come from the provider, and so does a bridged segment's gateway. An endpoint attachment's address, prefix length, gateway and allocation handle come from the provider, one per allocated family, plus a delegated prefix per family when one was requested and the provider declares `delegated_prefixes`. On a routed segment they describe the attachment's own link (section 3.3).

NICo records the allocations on the External entry and serves them to the host. It never allocates from an External segment itself. Allocations are released through the provider when the attachment is removed, which is the only way they are released.

NICo checks an allocation before recording it. On a bridged segment the address has to lie inside one of the segment's recorded prefixes. On a routed segment it has to be the upper address of a /31 or /127 inside the pool, with the gateway on the lower one. NICo stores each address against the `network_prefixes` row it belongs to, on the External entry and in `instance_addresses`, so an address outside every recorded prefix has nowhere to go. An allocation that fails the check is not recorded. The endpoint shows an error with the provider's values in the message, and the instance stays in `WaitingForNetworkConfig`.

One constraint comes from installation. Hosts without a DPU in DPU mode still boot from NICo over External segments, and NICo's boot and metadata services identify a host by its source address. Provider addresses must therefore be unique across the site. In v1, NICo refuses `overlapping_addresses` for External segments and records an error on a segment whose provider prefix overlaps an existing NICo prefix. [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843) asks for overlap where the provider declares it, and v1 doesn't get there. Lifting this needs boot and metadata lookups keyed by more than the source address (open question 5).

#### 3.7.1 What NICo Does With Provider Data

The provider returns more than addresses. v1 keeps NICo in the install path of a host on a tenant segment: NICo answers its DHCP and its boot and metadata requests. That decides which provider values NICo has to hold itself. The rule goes by who reads a value:

1. **Read by NICo's own subsystems.** Copied into NICo's tables, with the provider authoritative and the manager the only writer. Segment prefixes and gateways go to `network_prefixes`, where DHCP, DNS and the segment drain read them. An attachment's addresses go on the External entry, as an instance interface keeps them in `ip_addrs`, and into `instance_addresses` with their segment and VPC, where the new DHCP branch (section 3.8) and the segment drain find them. DNS reads them there too, and publishes forward and PTR records under the instance's hostname when the segment has a domain, as it does for any other instance's addresses. A routed attachment's link is kept the way `interface_prefixes` keeps the slice of a segment prefix an interface uses, with FNN's /31 as its example. Object state and the observed generation feed readiness and release.
2. **Needed by the tenant or the host's OS, and by nothing in NICo.** Passed through as the provider returned it, without a model. The provider-chosen tag of a tagged attachment and its delegated prefixes go on the External entry's status, next to its addresses, prefixes and gateways, the fields tenants already see on `InstanceInterfaceStatus`. For the OS, NICo serves the tenant's own cloud-init `network:` block and a `meta-data` with the instance id, cloud name, platform and hostname today, and neither carries an interface setting. v1 adds each interface's tag and delegated prefixes to the tenant `meta-data`, and a tenant can read them from the API before boot. On a host whose DPU is in DPU mode, the DPU's metadata service doesn't know External interfaces, since the DPU's config leaves them out, so the cloud-init `meta-data` and the API are where they appear. NICo generates no `network-config`.
3. **Internal to the provider.** Opaque or never returned. Handles stay in the provider object table. VNIs, the VLAN behind an untagged attachment and switch ports aren't in the contract. Neither are the quality-of-service and congestion settings for RoCE storage traffic, which the provider applies on its switches. NICo sets nothing on a NIC it doesn't manage, so the matching settings on the host's NIC are the tenant's. Which rail or plane a storage NIC is cabled to is part of the cabling the provider maps.

Tenant intent the provider needs is on the External entry: whether the attachment is tagged, and the delegated prefix length per family.

A later feature lands in one of the three the same way. Security-group results would be class 2, and anything a provider adds for its own bookkeeping is class 3.

The other consistent position is a fully external one: the provider also serves tenant DHCP, NICo installs over the provisioning network and then attaches tenant segments, and a host on a tenant network is identified by MAC and relay or by a token. NICo could then keep the provider's state as one document per object, and overlap would be possible. That changes boot and metadata for every External host, so v1 doesn't take it. Open question 5 asks whether a later version should.

### 3.8 Existing Networking Integration

- **Overlay suppression.** External interfaces get no NICo tenant overlay programming, the same way `Flat` interfaces get none today. The data plane kind drives this. The instance code gains the External interfaces of section 3.4. On a host with a DPU in DPU mode the DPU's network config leaves them out, and an update that changes only External interfaces still moves the instance's network config version, which the DPU acknowledges with no change of its own.
- **Provisioning and administrative networking.** Hosts keep NICo's existing provisioning path. A port whose endpoint has no attachments and asks for the provisioning network is on it, and the provider confirms it (section 3.4). While a host is on tenant segments, each External segment carries the DHCP relay targets for NICo's DHCP servers, and service prefixes for NICo's boot, metadata and API services, so hosts on tenant segments still reach them. The API is in the list because release and reprovisioning boot NICo's discovery image on the tenant network, as they do on a host with a DPU today, and Scout reports to Core from there before the host leaves it (section 3.10).
- **DHCP.** NICo's DHCP handling already identifies an interface by MAC and relay address. It gains one branch for External segments: it answers with the provider's allocation for that interface, and sends no offer while none is recorded. It never falls through to allocating from an External segment's prefix. A host with a DPU in DPU mode boots through its DPU as today. From ingestion on, its External interfaces ask for no network while they have no attachments, so they don't reach the provisioning network or NICo's DHCP there. Before ingestion they sit on the provisioning network like any new port, and open question 2 asks whether to close that window.
- **ETV, FNN and Flat.** Unchanged. Each change in this design is gated on the External type.

The two paths a host's DHCP and boot traffic can take:

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 300}}}%%
flowchart TB
    host["Host h-17, interface data0"]
    port["Switch port the provider maps data0 to"]
    prov["Provisioning network<br/>while the endpoint has no attachments<br/>and asks for it"]
    gw["Gateway of segment app<br/>while data0 is attached to app"]
    dhcp["NICo DHCP<br/>on an External segment: the provider's<br/>allocation for this MAC and relay, or no offer"]
    svc["NICo PXE, boot, metadata and API"]
    host --> port
    port --> prov
    port --> gw
    prov --> dhcp
    prov --> svc
    gw -->|"relays to dhcp_relay"| dhcp
    gw -->|"routes to service_prefixes"| svc
```

### 3.9 Reconcile Loop

One loop per provider makes every provider call. It does two kinds of work: changes that are queued, and a sweep.

**Generations.** The transaction that changes an object's desired state also raises its generation: creating, changing or deleting a VPC, a segment or a peering, allocating or updating an instance, writing a host's admin network selection, ingesting, decommissioning, force deleting or removing a host, and changing an interface's provider. A deleted object is raised once, so its `Delete` carries a generation above its last `Ensure` and keeps it across retries. The new value is the larger of the previous value plus one and the current time in microseconds. Within a row that is a counter. It also holds in the two cases where NICo loses the row. A host that is force-deleted and ingested again gets a new row under the same endpoint id, and a database restore rolls rows back. In both, the provider still holds the old value, and the next one NICo sends is above it because it is taken from the clock. This relies on the clock not being set back past the object's last change. So a higher generation always means newer intent.

**Queue.** Every `queue_interval` (default 5 s) the manager picks up the objects whose generation is ahead of the one observed `READY`, and the ones still `PENDING`. It sends the `Ensure` or `Delete`, or reads the object with `Get` when the call was already accepted. A child waits until its parent is observed `READY`, and after a provider change the new endpoint waits until the old provider's delete is observed.

**Sweep.** Every `sweep_interval` (default 5 min) the manager runs a full pass for drift, leftovers and anything the queue missed:

1. In one transaction, reads desired state from the database: the provider's live External VPCs with their peer sets, their External segments, and the endpoints of every ingested host interface that declares this provider, each with the attachments section 3.4 says it carries, or none, and its `idle` network. An object whose spec hash differs from the recorded one without a raised generation is raised here, so a write path that forgot the bump is still caught.
2. Reads observed state with `ListVpcs`, `ListSegments` and `ListEndpoints`.
3. Converges in order: VPCs, then segments, then endpoints for `Ensure`, and the reverse for `Delete`. It deletes only objects that have a row in the provider object table and whose NICo object is gone: a deleted VPC or segment, a host that left the site, or an endpoint whose interface now declares another provider (section 3.4). An object the provider lists with no row is reported and never deleted.
4. Writes what the provider reported into the provider object table, keyed by provider, kind and NICo id: handle, state, message, generation, spec hash, the generation last observed `READY`, and the observed result. Segment prefixes and endpoint allocations are also written where the rest of NICo reads them.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 360}}}%%
flowchart TB
    lock["Take the work lock for provider fabric-a"]
    desired["One transaction: read desired state<br/>live External VPCs and their peer sets, their segments,<br/>endpoints of host interfaces that declare this provider<br/>raise the generation of a changed spec the queue missed"]
    observed["ListVpcs, ListSegments, ListEndpoints"]
    ensure["Ensure VPCs, then segments, then endpoints<br/>only those missing, behind their generation,<br/>failed last time, still PENDING or drifted"]
    delete["Delete endpoints, then segments, then VPCs<br/>only rows whose NICo object is gone<br/>unknown objects are reported, never deleted"]
    write["Record per object: handle, state, message,<br/>generation, observed generation, spec hash<br/>segment prefixes to network_prefixes<br/>endpoint allocations to the External entry"]
    lock --> desired --> observed --> ensure --> delete --> write
```

Some properties of the loop:

- **Latency.** Readiness, release and a provider change each take up to one `queue_interval` to send the call. A provider that answers `READY` in the response is done there. One that answers `PENDING` is read again every `queue_interval` until it finishes, so its own deploy time is the rest. Drift and leftovers are found within one `sweep_interval`.
- **Generations and request ids.** An object's generation only grows. It survives tenancies, because the endpoint's row stays when the host moves to another tenant, provider changes, because NICo keeps an endpoint's generation with the endpoint (section 3.4), and a lost row, because the next value comes from the clock. Request ids are `<nico id>:<generation>`. A retry after a crash or a lost response sends the same id, and an id never repeats one from earlier intent. Two calls at the same generation are one request with one spec, so their order doesn't matter. The provider orders calls by generation and converges on the spec. Request ids are for audit.
- **Ensure only when needed.** An object is ensured when it is missing from the listing, its generation is newer than the one observed `READY`, the last attempt failed, it is still `PENDING`, or the listing differs from the spec, such as an endpoint missing an attachment. A converged pass makes no writes.
- **Failures stay local.** An error on one object is recorded on that object and the pass continues. Children of a VPC whose `Ensure` failed in this pass are skipped, except endpoint changes that only remove attachments, so one broken VPC never holds up a release. `UNAVAILABLE` and `RESOURCE_EXHAUSTED` keep the previous state and update the message.
- **One worker at a time per provider.** The loop takes a work lock keyed by the provider's name, using the work lock manager the InfiniBand monitor uses with its single key. The lock is a lease, which is why calls also carry generations.
- **No transaction across a provider call.** Each step reads, calls, then writes, which the existing transaction lints enforce.

Because the queue reads generations from the database and the sweep recomputes desired state from it, creation, attachment, release, drift repair and garbage collection all go through one path, and an outage on either side delays convergence without losing intent. Creating a VPC and a segment looks like this:

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant T as Tenant
    participant C as NICo Core
    participant M as External VPC<br/>manager
    participant A as Provider<br/>agent
    T->>C: CreateVpc(External,<br/>fabric-a)
    T->>C: CreateSegment(routed,<br/>IPv4, /24)
    Note over C: capabilities checked,<br/>segment Provisioning
    M->>A: EnsureVpc(spec,<br/>generation 1)
    A-->>M: handle, PENDING
    M->>A: EnsureSegment(spec,<br/>generation 1)
    A-->>M: handle, PENDING
    Note over M,A: a later poll
    M->>A: ListVpcs, ListSegments
    A-->>M: READY at 1,<br/>prefix
    M->>C: handles, state,<br/>network_prefixes
    Note over C: segment Ready
    C-->>T: Ready, with the<br/>provider's prefix
```

### 3.10 Readiness, Release and Reassignment

Instance readiness follows the pattern in `docs/architecture/networking_integrations.md`. The External endpoint status joins the per-integration `configs_synced`, and `WaitingForNetworkConfig` waits until every External endpoint of the host is `READY` at its current generation, with allocations recorded for the instance's attachments, so a NIC the instance doesn't list is off the provisioning network before the tenant OS boots. On a host with a DPU in DPU mode it still waits for the DPU as well, so both kinds of interface are ready first. A tenant OS never boots before its network exists.

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant H as Host h-17
    participant C as NICo Core
    participant M as External VPC<br/>manager
    participant A as Provider<br/>agent
    Note over C: instance on h-17,<br/>data0 on segment app
    Note over C: data0 checked against<br/>the expected machine,<br/>interface pending
    M->>A: EnsureEndpoint(data0,<br/>[app], generation 4)
    A-->>M: PENDING
    Note over M,A: a later poll
    M->>A: ListEndpoints
    A-->>M: READY at 4: address,<br/>prefix length,<br/>gateway, handle
    M->>C: allocation recorded<br/>on the interface
    Note over C: WaitingForNetworkConfig<br/>clears
    C->>H: reboot to install<br/>the tenant OS
    H->>C: DHCP through the<br/>segment's relay
    C-->>H: the provider's address<br/>for this MAC and relay
```

A network update on a running instance goes through `NetworkConfigUpdate` the same way. `WaitingForConfigSynced` waits for the new generation, and `ReleaseOldResources` drops the allocations of removed attachments once the provider reports them gone.

Release is where [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843)'s requirement that the previous tenant's access is removed before reuse is enforced. It uses the existing release states:

1. The endpoints keep the tenant's attachments through `BootingWithDiscoveryImage`, as the DPU keeps the tenant network, so the host reboots into Scout on the tenant segment and Scout reports to Core over it that the tenant OS is gone. A tenant OS that is still running never reaches the provisioning network. When `SwitchToAdminNetwork` sets the host's selection, every External endpoint of the host is wanted with no attachments and its `idle` network, the ones the instance listed and the ones it didn't. The manager sends `EnsureEndpoint` with an empty list at the new generation, even if a listing already shows them isolated.
2. On a host without a DPU in DPU mode, Scout comes up this way only while the endpoint of the `primary` interface is observed `READY` with the instance's attachments. That endpoint has no working attachment when the instance was deleted before its network converged, which `WaitingForNetworkConfig` allows, when the allocation failed its check, or when the provider lost the port later. A restart would then boot the host into a segment that can't serve it. NICo checks this before each restart of the release, and when the check fails it powers the host off through its BMC. Once the BMC reports the host off, NICo sets the selection, and once the endpoints are observed isolated on the provisioning network, it powers the host on, so Scout boots and reports there. Reprovisioning during a tenancy has to keep the tenant's attachments, so it has no such path, and a broken boot interface holds it until the provider repairs the port.
3. `WaitingForNetworkReconfig` already waits for service VPC endpoints, extension services and InfiniBand cleanup before its reboot. It also waits until each External endpoint of the host is `READY` at that generation with no attachments, so a host without a DPU in DPU mode restarts on the provisioning network. An External interface of a host with a DPU in DPU mode is on no network at that point, since that host restarts through its DPU. On a host with a DPU in DPU mode this is one more thing the state waits for, next to the DPU.
4. The instance is then deleted as it is today, and its allocations go with it.

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant H as Host h-17
    participant C as NICo Core
    participant M as External VPC<br/>manager
    participant A as Provider<br/>agent
    Note over C: instance marked<br/>deleted, host reboots
    H->>C: Scout reports over<br/>segment app
    Note over C: SwitchToAdminNetwork
    M->>A: EnsureEndpoint(data0,<br/>[], generation 5)
    Note over A: removals first,<br/>generation 4 can no<br/>longer take effect
    A-->>M: READY at 5,<br/>no attachments
    M->>C: observed isolated<br/>at generation 5
    Note over C: WaitingForNetworkReconfig<br/>clears
    C->>H: reboot onto the<br/>provisioning network
    Note over C: instance deleted,<br/>allocations dropped
    Note over H,A: the next tenant gets new attachments and allocations at generation 6
```

Instance termination has no bypass: `WaitingForNetworkReconfig` waits for isolation. Host reset runs only on a host ingested through DPF, so on a host whose DPU is in DPU mode, and its `DeletingInstance` step sets the selection itself and waits for the DPUs and for Service VPC cleanup before it deletes the instance. It waits there for the External endpoints to be isolated too. Machine force deletion is different. `AdminForceDeleteMachine` removes the instance and the machine records, and today it is refused while Service VPC cleanup or DPF removal is unconfirmed unless the request sets `allow_delete_with_orphaned_dpf_crds`. That option's name and help text describe a DPF and Service VPC risk. The risk here is a switch port left on a tenant's segments, so External endpoints get an option of their own: `allow_delete_with_attached_external_endpoints`, `--allow-delete-with-attached-external-endpoints` on `nico-admin-cli machine force-delete`. Like the existing option it applies to one request and has to be repeated on every poll until the deletion completes. A host with a DPU in DPU mode and External interfaces can need both. Without it, force deletion is refused while an External endpoint of the host has not been observed `READY` with no attachments at its isolating generation. With it, the operator accepts that the host's switch port may still be on the previous tenant's segments, and the request is logged with the endpoints concerned.

The obligation outlives the machine record. The endpoint's row in the provider object table is keyed by provider and endpoint id and doesn't reference the machine row, so it stays, still wanting no attachments, and the manager keeps sending the isolating call. Its `idle` network is `NONE` on every host. Force deletion can't wait for Scout, so on a host without a DPU in DPU mode a tenant OS may still be running. Site exploration ingests such a host again only after powering it off through its BMC: the manager then asks for `PROVISIONING`, and site exploration powers the host on once the endpoint is observed there. If the host is ingested again while that row shows the endpoint not isolated, NICo puts the health alert `ExternalEndpointCleanupPending` on it, classified `prevent_allocations`, so it can't go to a tenant. The manager clears the alert when it observes the endpoint `READY` with no attachments at that generation. `IbCleanupPending` does the same for InfiniBand at instance termination, where the machine record stays and the alert can live on it throughout.

A host given to the next tenant gets new attachments and new allocations at a higher generation. Nothing from the previous tenant is reused.

A segment marked deleted waits in `Deleting` until the provider no longer lists it, after the existing `DrainAllocatedIps` step. A segment the provider never listed still gets a `DeleteSegment`, so an older `Ensure` still in flight can't create it afterwards. A VPC's provider object goes the same way once its segments are gone:

```mermaid
%%{init: {"sequence": {"actorMargin": 24, "width": 120}}}%%
sequenceDiagram
    participant T as Tenant
    participant C as NICo Core
    participant M as External VPC<br/>manager
    participant A as Provider<br/>agent
    T->>C: DeleteSegment(app)
    Note over C: segment Deleting,<br/>NICo addresses drained
    M->>A: DeleteSegment(app,<br/>generation 2)
    A-->>M: ok
    M->>A: ListSegments
    A-->>M: app not listed
    M->>C: row removed
    Note over C: segment deleted
    T->>C: DeleteVpc(prod)
    M->>A: DeleteVpc(prod,<br/>generation 2)
    A-->>M: ok
    M->>A: ListVpcs
    A-->>M: prod not listed
    M->>C: row removed
```

The provider refuses its `DeleteVpc` with `FAILED_PRECONDITION` while the VPC still has segments, and `DeleteSegment` while an endpoint is attached. The segment controller already waits in `DrainAllocatedIps` while addresses are allocated from a segment, and provider allocations count there too, because they are in `instance_addresses`. So in practice these refusals only come from a race, and the manager retries.

NICo VPCs have no lifecycle state. Core's `DeleteVpc` sets the `deleted` timestamp in the request, and that stays so for External VPCs. To the tenant and the REST API the VPC is gone at once and its name can be used again. What remains is the provider object row, which the manager deletes at the provider and removes once the provider stops listing it. A provider that is slow to delete can therefore hold the old VPC when a new one with the same tenant and name arrives, which is why the name is not a key in the contract (section 3.5).

Core's `DeleteVpc` doesn't check for segments today. Its database check refuses only while VPC prefixes, instance addresses or instance network configs reference the VPC, so a VPC whose segments have no instances can be deleted. For an External VPC that would strand the segments: they're no longer desired because their VPC isn't live, they can't be deleted because their NICo objects still exist, and the provider refuses `DeleteVpc` every time. So Core refuses to delete an External VPC that still has segments, which is the contract's precondition applied one step earlier.

Three deletes can wait forever on a provider that never confirms: a segment in `Deleting`, a VPC's provider object behind it, and an endpoint at the old provider after an interface changed provider. For these an operator can abandon the provider object with `nico-admin-cli external-vpc object abandon`, which takes a reason and is audit logged. NICo then treats the object as gone for its own purposes: the segment finishes deleting, or the new provider's endpoint is ensured. The row stays, marked abandoned. The manager keeps retrying the delete at the same generation, and the object counts as left over (section 4.2) until the provider stops listing it. An endpoint that still owes isolation at its current provider can't be abandoned. That case is the force deletion option above.

### 3.11 Security Groups

v1 carries no security groups in the contract, matching [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843)'s out-of-scope note on portable enforcement, and NICo refuses security group ids on External VPCs and their instances. [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843) also asks that a provider which does support them confirms what it applied per target. The contract leaves room for that as a later capability. NICo's existing network security group objects would be the intent, and `READY` at a generation would confirm what was applied to each VPC or endpoint, under the same honest-reporting rule. Open question 6 asks whether that model is right before it is added.

### 3.12 Conformance Suite and Reference Provider

The `network-provider` crate ships an in-memory provider that models VPCs, segments, endpoints and allocations, and can delay realization, which is how the suite checks ordering and superseding. The conformance suite runs the same checks against the in-memory provider, against the gRPC client talking to the reference agent, and against any provider an adapter author points it at. It covers invariants 3 to 6, the two-identity check of invariant 2, two VPCs with the same tenant and name, generation fencing, the status codes in section 3.5, the fixed-field rule for segments, both `idle` values, and the addresses of each segment mode from section 3.3, including that no two attachments on a routed segment share a link. Lost responses, restarts and agent outages are covered by the manager's tests in milestones 7 and 8, which fail calls at the client and repeat them with the same generation.

### 3.13 Compatibility and Migration

The migrations add `external` to the VPC and segment type enums, the provider name on `vpcs`, and the provider spec on `network_segments`. A new table holds provider object state, with the generation and observed generation per object. The instance's network config gains the list of External entries, and its network status a matching list with the addresses, the provider's tag and the delegated prefixes, in `forge.proto` and in the stored config. Both default to empty, so existing rows read as having none. A Core that predates the lists ignores them when it reads an instance and drops them if it writes the config back, so a site configures a provider only once every Core runs a release that has them, and doesn't roll Core back past that release while External instances exist. REST and `nico-admin-cli` get the lists through the same `forge.proto` messages. The expected machine's interfaces gain an optional provider name. Existing VPCs and segments are not touched. Expected machines need no migration: the logical name and the provider are checked only for hosts placed on External VPCs. Converting an existing `Flat` VPC to `External` is refused in v1 (open question 7).

### 3.14 Implementation Milestones

Each step is its own pull request and leaves the tree working with no providers configured.

1. This document.
2. The contract: protobuf, trait, in-memory provider and conformance suite ([#9952](https://github.com/dsx-ai-factory/infra-controller/pull/9952), which follows this document).
3. The gRPC client and server, and the reference agent binary.
4. The `External` VPC type and provider configuration.
5. External segments, held in `Provisioning` until the provider reports prefixes.
6. Endpoint naming and the provider declared per interface, the External interface list with its checks at allocation on hosts with and without a DPU in DPU mode, and pending External interfaces.
7. The reconcile loop for VPCs and segments, with the provider object table, generations, the queue, the sweep and garbage collection.
8. Endpoints from ingestion and allocations in the loop, with their validation, readiness, the release check and its power-off path, the wait in host reset, the force deletion option with its alert and the power-off before re-ingestion, and the abandon action.
9. The DHCP branch, relay targets and service prefixes.
10. REST: the External type, provider selection and status, and the External interface entries with their status, in the tenant API.

## 4. Technical Considerations

### 4.1 Security

NICo authenticates to each agent with mTLS and its workload identity, and the agent accepts only listed identities on top of the chain check. Fabric credentials stay with the agent, so compromising NICo does not yield them. Ownership is enforced by the provider per client identity, and garbage collection only reaches objects NICo recorded. Tenant authorization is unchanged, because tenants only reach provider-backed resources through NICo's existing VPC, segment and instance APIs, scoped to their organization. Provider handles and messages are never accepted from tenants.

### 4.2 Observability

The manager exports, per provider: pass duration, calls and writes per pass (zero writes at steady state), errors by status code, objects not ready, objects the provider lists that NICo has no row for, and objects left over after a force deletion or an abandon. Logs carry the request id, the generation and the NICo object id. VPC, segment and instance status show the provider's state and message.

### 4.3 Scale

Routine work is the queue, which scales with what changed. The sweep lists each object kind once per provider, a page at a time, and writes only differences. Its interval can grow with the site without slowing readiness or release.

### 4.4 Acceptance Criteria

These are [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843)'s Definition of Done, with the checks that show each one:

1. An operator defines a provider in configuration, and an External VPC can name it.
2. A tenant creates and deletes an External VPC, segment and instance endpoints through NICo APIs, and the provider ends with nothing left for them.
3. Families, delegated prefixes and peering work where declared, and are refused at the API where not. Overlapping addresses and one-way peering are refused in v1 (sections 3.2 and 3.7).
4. With injected failures and lost responses, a restarted Core, an unavailable agent and a stalled pass, the provider ends with one object per NICo object and no leaked allocations, and no call older than an accepted one takes effect.
5. After release, every External endpoint of the host is observed with no attachments on its `idle` network at the release generation before the host's last reboot, and reassignment to another tenant gets new allocations. A release whose boot interface has no working attachment powers the host off before its endpoints leave the tenant's segments, and a force-deleted host's ports reach the provisioning network only after it is powered off.
6. A tenant cannot see or attach to another organization's External VPCs or segments.
7. Existing ETV, FNN and Flat tests pass unchanged, and a host with a DPU in DPU mode can carry an FNN interface and an External interface, with readiness and release waiting for both.
8. A real fabric integration shows provisioning, connectivity, isolation, peering, release and reprovisioning.
9. The conformance suite passes against the in-memory provider and the reference agent.

## 5. Alternatives Considered

**NICo programs switches directly.** One system fewer, but NICo would become a fabric controller and inherit switch drivers and NOS lifecycle for every vendor.

**The provider owns tenant intent.** Nothing to build in NICo, but placement, DHCP, PXE and inventory stay in NICo, so isolation would rest on another system's tenancy model and the audit trail would be split.

**State controllers call the provider directly.** The InfiniBand partition controller does this with UFM. One loop per provider keeps ordering, retries and failure scope in one place, and keeps provider latency out of the state controllers.

**Event-driven calls only.** Lower latency, but events are lost across restarts and cannot repair drift or collect orphans. The queue reads generations from the database, so it gets the latency without depending on a delivered event, and the sweep repairs drift.

**Ordering by arrival.** Simpler for providers, but NICo's work lock is a lease, so a stalled pass can deliver an old call after a newer one. Generations make the order explicit.

**In-process plugins per provider.** No network hop, but vendor code and credentials would run inside NICo and be tied to its release cycle and language.

## 6. Relationship to Other Work

- **[#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843).** The tracking issue this document designs.
- **[#9952](https://github.com/dsx-ai-factory/infra-controller/pull/9952).** The contract, milestone 2. It follows this document.
- **[#982](https://github.com/dsx-ai-factory/infra-controller/issues/982) (modular SDN).** This is the switch-managed slice of that direction, with NICo keeping intent and the provider realizing it.
- **`Flat` ([#1522](https://github.com/dsx-ai-factory/infra-controller/issues/1522)).** `Flat` stays as it is. `External` is the type for sites that want NICo to drive the fabric through a provider.
- **[#8864](https://github.com/dsx-ai-factory/infra-controller/issues/8864) (VPC lifecycle events).** Events would help a provider react sooner. The reconcile loop gives a path that does not depend on never missing one. The issue also asks for the read side of a model where NICo stays authoritative and an external controller configures the fabric for VPCs NICo owns (section 1.3 and open question 11).
- **ResourcePoolBackend ([#7129](https://github.com/dsx-ai-factory/infra-controller/issues/7129)).** Remote backends behind a contract with conformance checks. This design uses the same shape for networking.

## 7. Open Questions

1. **Provider definition.** Configuration only for v1, or also an API object, as [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843) allows?
2. **Provisioning before ingestion.** NICo ensures a host's endpoints once the host is ingested. Before that, a new host's port has to default to the provisioning network at the provider, so the External NICs of a host whose DPU is in DPU mode sit there until ingestion. Should NICo ensure endpoints from the expected machine, before the host is discovered?
3. **Identity evidence.** Should NICo pass what it observes (LLDP neighbors reported by Scout, learned MACs) with an endpoint so the provider can check cabling, or does identity rest on the agreed identifiers only?
4. **IPAM gap notes.** [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843) refers to gap notes for delegated IPAM. What do they cover beyond section 3.7?
5. **How external, and overlap.** v1 keeps NICo in the install path of hosts on tenant segments, which is why it copies the provider's addresses and refuses overlap (section 3.7.1). Should a later version let the provider serve tenant DHCP, with hosts identified by MAC and relay or by a token? And for peerings: what does NICo need to model for one-way peerings, overlapping aggregates and address translation between peers, and what stays opaque in the provider?
6. **Security groups.** Reuse NICo's network security groups as the intent, with applied state reported per target, or a provider-specific policy?
7. **Flat to External.** Is an in-place change worth supporting for sites that already run `Flat` VPCs on hand-configured switches?
8. **Packaging.** Contract, manager, in-memory provider, reference agent and conformance suite in this repository, adapters outside it. Is that the split maintainers want?
9. **The type's name.** `External` is [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843)'s name, and NICo's routing profiles already use the word for something else (section 3.2). Should the type be `ProviderManaged`, the data plane kind this document introduces, or `Delegated`?
10. **Spectrum-X east-west without a DPU in DPU mode.** v1 reads [#9843](https://github.com/dsx-ai-factory/infra-controller/issues/9843)'s Spectrum-X fabrics carrying RoCE as the switches of a north-south and storage fabric, and leaves east-west between GPUs to SPX partitions. On hosts without Weave and XPlane, and without a DPA that takes the partition, an SPX partition has to be enforced on the backend switches of every plane, the way UFM applies an InfiniBand partition. That's follow-up work. Should a provider realize it, reusing the endpoint part of the contract with an endpoint per SuperNIC port, or should it follow InfiniBand, where a fabric monitor applies partition membership through the fabric manager? Either way, rail and plane placement and the RoCE settings need a place in section 3.7.1.
11. **Providers that extend NICo's VPCs.** A provider could also extend an existing FNN VPC to hosts without a DPU in DPU mode, with NICo's VNI, route targets, prefixes and addresses in the specs and only status coming back (section 1.3). Should that be a mode of this contract, declared as a capability with those fields added to the specs, or a separate contract that shares the endpoint, generation and release parts?
