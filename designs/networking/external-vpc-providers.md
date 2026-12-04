# External VPC Providers

## Software Design Document

Revision history: 0.1 (2026-11-30) and 0.2 (2026-12-01), delegated network provider with switch-port membership. 0.3 (2026-12-02), rewritten against #9843: External VPCs, named providers, endpoints and provider-owned IPAM.

# **1. Introduction**

NICo's built-in VPC types tie the tenant network lifecycle to NICo's own implementations. ETV and FNN are realized on the DPU in front of each host. `Flat` lets someone else build the network, but NICo gives that someone no contract: nothing tells them when a VPC or segment needs to exist, when an instance interface should join it, which addresses to hand out, or when it is safe to give the host to the next tenant.

#9843 asks for an External VPC type whose realization is delegated to a provider. NICo stays authoritative for tenant objects, ownership, authorization, desired configuration and lifecycle. The provider owns how the network is realized on its fabric, which port an interface maps to, and the addresses it allocates. This document is the design for that, organized so each part of #9843 maps to a section.

## **1.1 Purpose**

One design that NICo maintainers, fabric-controller vendors and site operators can build against:

1. An `External` VPC virtualization type, with each External VPC bound to one named provider for its whole life.
2. A versioned provider contract, as a Rust trait and an equivalent gRPC service, covering VPCs, segments and endpoints.
3. One reconcile loop per provider in NICo, which is the only code that calls a provider.
4. Safety rules in the contract, checked by a conformance suite that any provider can run.

Everything is additive. With no providers configured, External VPCs are refused and nothing else changes.

## **1.2 Definitions**

- **Provider.** An external system that realizes External VPCs on a fabric: a vendor fabric manager, an SDN controller, or an in-house tool.
- **Provider agent.** The service that implements the contract for one provider. It is run by the network operator, next to the fabric, and holds all fabric credentials.
- **Endpoint.** One logical network interface of one host, identified by a host reference and a logical interface name. An endpoint is attached to zero or more segments.
- **Attachment.** One segment an endpoint is on. Each attachment carries the addresses the provider allocated for it, and optionally an 802.1q tag.
- **Handle.** The provider's opaque identifier for an object or an allocation. NICo stores it and sends it back, and never parses it.
- **Capability.** A feature the provider declares through `GetCapabilities`. NICo relies only on declared capabilities and refuses tenant requests that need anything else.

## **1.3 Scope**

In scope for v1, following #9843:

- Switch-managed Ethernet fabrics, with bridged and routed tenant segments, including Spectrum-X fabrics carrying RoCE.
- Hosts without a DPU, or with the DPU in NIC mode, attached through their own NICs.
- IPv4, IPv6, delegated prefixes, overlapping address space and same-provider peering, each where the provider declares it.

Out of scope for v1, as in #9843: DPU eSwitch realization and VF/SF allocation, InfiniBand partitions, NVLink partitions, and portable security-group or ACL enforcement. Vendor adapters live outside this repository. Underlay configuration (routing, MLAG, switch provisioning, NOS upgrades) stays with the network operator.

### **1.3.1 Assumptions, Constraints, Dependencies**

- NICo and the provider agree on how to name a host and its interfaces. NICo sends the machine id, the serial number, the logical interface name from the expected machine and the interface MAC. The provider maps those to its own ports.
- NICo and the agent authenticate each other with mTLS. NICo uses its existing workload identity, and the agent accepts only listed client identities.
- Hosts on External VPCs still install through NICo (DHCP, iPXE, Scout), so the provider must be able to relay DHCP to NICo and let hosts reach NICo's boot and metadata services. Section 3.8 covers what that implies for addressing.

# **2. System Architecture**

## **2.1 High-Level Architecture**

```
tenant / operator
      |  NICo API (VPC, segment, instance)
      v
  NICo Core  -- writes desired state -->  Postgres  <-- reads desired state, writes observed state --+
      |                                                                                              |
      | state controllers wait on observed state                                                     |
      v                                                                                              |
  network-segment controller, machine controller                       External VPC manager (one loop per provider)
                                                                                     |
                                                                                     | network_provider.v1alpha1 (gRPC, mTLS)
                                                                                     v
                                                                               provider agent  -->  fabric controller  -->  switches
```

Tenants and operators use the existing NICo APIs. The VPC, segment and instance handlers write desired state as they do today. The External VPC manager reads it, calls the provider, and writes what the provider reports into NICo. The state controllers never call a provider. They wait on what the manager recorded, the same way instance readiness waits on DPU and InfiniBand state today.

## **2.2 Component Breakdown**

- **`network-provider-api`**: the protobuf contract, `network_provider.v1alpha1`.
- **`network-provider`**: the `NetworkProvider` trait, the gRPC client and server, an in-memory provider, and the conformance suite.
- **`network-provider-sim`**: a reference agent that serves the in-memory provider over the contract, for development, CI and adapter authors.
- **External VPC manager**: a new crate started from `api-core`, in the shape of the InfiniBand and NVLink monitors.
- **Core changes**: the `External` VPC type, the External segment type, endpoint naming at allocation, readiness, release gating and the DHCP branch described in section 3.

# **3. Detailed Design**

## **3.1 Providers**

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

## **3.2 External VPCs**

`VpcVirtualizationType` gains `External` (`external`, `EXTERNAL = 7` in `forge.proto`), with data plane kind `ProviderManaged`. Creating an External VPC requires a `network_provider` naming a configured provider. Other types refuse the field.

- The provider is fixed for the VPC's life. Changing a VPC's type into or out of `External` is refused.
- NICo allocates no VNI for an External VPC. The provider decides how the VPC is realized.
- Peering is allowed only between External VPCs of the same provider, and only when it declares `peering`. Peering with another provider's VPC or another type is refused at the API.

## **3.3 Segments**

The new segment type `External` is allowed only in External VPCs, and External VPCs allow only it. A tenant does not give prefixes at creation. The request says what to ask the provider for: bridged or routed, which address families, and an optional prefix length per family. NICo refuses families, modes or lengths the provider does not declare.

The segment stays in `Provisioning` until the provider reports it realized with its prefixes and gateways. The manager then records them as ordinary `network_prefixes` rows, so DHCP, DNS and instance addressing keep using the keys they use today, and the segment controller moves the segment to `Ready`. A segment has no VLAN or VNI in NICo. Those are the provider's decisions and are not exposed in the tenant API, as #9843 requires.

After creation, only the DHCP relay targets and service prefixes may change. Prefixes, mode and families are fixed, so addresses already handed out stay valid.

## **3.4 Endpoints**

An endpoint is one host interface, identified by a host reference (machine id and serial number) and an interface reference (logical name and MAC). The logical name is the one the expected machine declares for that interface, so it is stable across reboots, reinstalls and NIC renumbering, and it is the identifier the provider and the site's cabling records agree on.

At instance allocation, each interface on an External segment names its logical interface. NICo checks the name against the expected machine and records the interface as pending, with no NICo-allocated addresses. In v1, an instance's interfaces are either all on External segments or none are, and the host must have no DPU in DPU mode.

An endpoint can carry several attachments, one per segment, which is how one port carries several networks. At most one attachment is untagged. The others carry an 802.1q tag the provider returns, when the provider declares `tagged_attachments`.

The endpoint id is stable per host interface and is reused when the host moves to another tenant. An endpoint with no attachments reaches no tenant segment, so isolating a host is an `EnsureEndpoint` with an empty list.

## **3.5 Provider Contract**

The contract is a gRPC service with an equivalent Rust trait. NICo calls the trait, and the gRPC client implements it, so the in-memory provider and a remote agent are interchangeable in tests.

| Object | Calls | Provider returns |
|---|---|---|
| Capabilities | `GetCapabilities` | contract version, adapter identity, declared capabilities |
| VPC | `EnsureVpc`, `DeleteVpc`, `GetVpc`, `ListVpcs` | handle, state, message |
| Segment | `EnsureSegment`, `DeleteSegment`, `GetSegment`, `ListSegments` | handle, state, prefixes and gateways once ready |
| Endpoint | `EnsureEndpoint`, `DeleteEndpoint`, `GetEndpoint`, `ListEndpoints` | handle, state, and per attachment: tag, addresses, prefix length, gateway, allocation handle, delegated prefixes |

The calls are declarative. `Ensure` converges an object to the full spec NICo sends, `Delete` removes it, and `Get` and `List` report what is realized. Every mutating call carries a NICo request id. Each object has a state of `PENDING`, `READY` or `ERROR`, plus a message for operators that NICo shows without interpreting.

Capabilities: `ipv4`, `ipv6`, `bridged_segments`, `routed_segments`, `tagged_attachments`, `delegated_prefixes`, `overlapping_addresses`, `peering` and `dhcp_relay`. A call that needs an undeclared capability is answered `UNIMPLEMENTED`, and NICo checks the same capabilities at its API so the tenant sees the refusal first.

Errors use standard status codes. `NOT_FOUND` is for a missing parent or a `Get` of an unknown object. `FAILED_PRECONDITION` is for an endpoint the provider cannot map, or for deleting a VPC with segments or a segment with endpoints. `INVALID_ARGUMENT` is for malformed intent or a change to a fixed field. `RESOURCE_EXHAUSTED` is for no prefix, address or tag left. `UNAVAILABLE` is for a controller or agent failure. NICo retries the last two on later passes.

Push events are not part of v1. A provider that takes minutes to deploy reports the object as `PENDING` and finishes on a later call.

## **3.6 Contract Invariants**

#9843 asks for idempotency, retries and observation of applied state. These are the rules that make that hold for every provider. The conformance suite checks each one.

1. **Idempotent.** Every mutating call can be repeated with the same result, and a call that finds the object converged makes no downstream writes.
2. **Ownership.** The provider owns the objects it creates for NICo and nothing else, so listing and garbage collection never touch objects other tools created.
3. **Ordered per object.** Calls for one object take effect in the order received. A newer `Ensure` or `Delete` supersedes an older unfinished one, which then never takes effect. Without this, a slow attach issued before a release could land after it.
4. **Honest reporting.** `Get` and `List` report what is realized on the fabric. An object that was recorded but failed to deploy is reported as not ready. Many controllers write their own database first and deploy afterwards, and if the listing reported the database, NICo would never retry the failed deploy.
5. **Stable allocations.** An attachment keeps its addresses and allocation handle from creation until it is removed. Repeating `EnsureEndpoint` never allocates again, and removing an attachment releases its allocations.
6. **Removals first.** When one `EnsureEndpoint` removes some attachments and adds others, the removals take effect first, and removing attachments is never refused.
7. **Audit.** Every downstream change is tagged with the NICo request id that caused it.

## **3.7 Delegated IPAM**

For External VPCs, the provider's allocations are authoritative. A segment's prefixes and gateways come from the provider. An endpoint attachment's address, prefix length, gateway and allocation handle come from the provider, one per allocated family, plus a delegated prefix per family when one was requested and the provider declares `delegated_prefixes`.

NICo records the allocations on the instance interface and serves them to the host. It never allocates from an External segment itself. Allocations are released through the provider when the attachment is removed, which is the only way they are released.

One constraint comes from installation. Hosts on External VPCs still boot from NICo, and NICo identifies booting hosts by their DHCP lease and source address. Provider addresses for hosts that boot from NICo must therefore be unique across the site. In v1, NICo records an error on a segment whose provider prefix overlaps an existing NICo prefix, and it does not use `overlapping_addresses` for such hosts. Lifting that needs a boot path keyed by more than the address (open question 5).

## **3.8 Existing Networking Integration**

- **Overlay suppression.** External interfaces get no NICo tenant overlay programming, the same way `Flat` interfaces do today. The External type's data plane kind drives this, and no new switch is added in the instance code.
- **Provisioning and administrative networking.** Hosts keep NICo's existing provisioning path. An External segment can carry the DHCP relay targets for NICo's DHCP servers, and service prefixes for NICo's boot and metadata services, so the provider lets hosts on tenant segments reach them. NICo's DHCP handling gains one branch for External interfaces: it answers with the provider's allocation for the interface, keyed by MAC and relay address, instead of allocating one.
- **ETV, FNN and Flat.** Unchanged. Each change in this design is gated on the External type.

## **3.9 Reconcile Loop**

One loop per provider makes every provider call. Each pass:

1. Reads desired state from the database: the provider's live External VPCs with their peer sets, their External segments, and the endpoints of instances placed on them.
2. Reads observed state with `ListVpcs`, `ListSegments` and `ListEndpoints`.
3. Converges in order: VPCs, then segments, then endpoints for `Ensure`, and the reverse for `Delete`. Anything the provider lists that NICo no longer wants is deleted. That is how a VPC is cleaned up after its row is gone.
4. Writes what the provider reported into one table keyed by provider, kind and NICo id: handle, state, message, the hash of the last accepted spec, and the observed result. Segment prefixes and endpoint allocations are also written where the rest of NICo reads them.

Some properties of the loop:

- **Request ids are derived.** An `Ensure` uses `<nico id>:<spec hash>` and a `Delete` uses `<nico id>:delete`. A retry after a crash or a lost response sends the same id, so the provider can recognize it, and NICo needs to persist nothing before a call. Endpoint ids are reused across tenants, so an endpoint's hashed spec includes the instance it was built for, and an endpoint's `Delete` uses `<nico id>:<last accepted spec hash>:delete`. The ids of one tenancy never repeat in the next.
- **Ensure only when needed.** An object is ensured when it is missing from the listing, its spec hash changed, the last attempt failed, it is still `PENDING`, or the listing differs from the spec, such as an endpoint missing an attachment. A repeated `Ensure` carries the same request id. A converged pass makes no writes.
- **Failures stay local.** An error on one object is recorded on that object and the pass continues. Children of a VPC whose `Ensure` failed in this pass are skipped. `UNAVAILABLE` and `RESOURCE_EXHAUSTED` keep the previous state and update the message.
- **One pass at a time per provider.** The loop takes a work lock keyed by the provider's name, as the InfiniBand monitor does, so several Core replicas never double the provider traffic.
- **No transaction across a provider call.** Each step reads, calls, then writes, which the existing transaction lints enforce.

Because desired state is recomputed from the database on every pass, creation, attachment, release, drift repair and garbage collection all go through one path, and an outage on either side delays convergence without losing intent.

## **3.10 Readiness, Release and Reassignment**

Instance readiness follows the pattern in `docs/architecture/networking_integrations.md`. The external endpoint status joins the per-integration `configs_synced`, and `WaitingForNetworkConfig` waits until every External endpoint of the instance is `READY` with its allocations recorded. A tenant OS never boots before its network exists.

Release is where #9843's requirement that the previous tenant's access is removed before reuse is enforced:

1. On release, NICo issues an explicit `EnsureEndpoint` with no attachments for each of the instance's endpoints, even if a listing already shows them isolated. Invariant 3 makes it supersede any attach still in flight.
2. The release reboot into the provisioning path waits until that call has succeeded and a listing read after it shows the endpoint with no attachments.
3. Only then are the allocations dropped from NICo and the instance deleted. Reset and force-delete go through the same gate.

A host given to the next tenant gets new attachments and new allocations. Nothing from the previous tenant is reused.

A segment marked deleted waits in `Deleting` until the provider no longer lists it, after the existing drain of NICo addresses. A segment the provider never saw proceeds at once.

## **3.11 Security Groups**

v1 carries no security groups in the contract, matching #9843's out-of-scope note on portable enforcement. #9843 also asks that a provider which does support them confirms what it applied per target. The contract leaves room for that as a later capability. NICo's existing network security group objects would be the intent, and `Get` and `List` would report what was applied to each VPC or endpoint, under the same honest-reporting rule. Open question 6 asks whether that model is right before it is added.

## **3.12 Conformance Suite and Reference Provider**

The `network-provider` crate ships an in-memory provider that models VPCs, segments, endpoints and allocations, with hooks to fail a call before it takes effect or to lose its response after it does. The conformance suite runs the same checks against the in-memory provider, against the gRPC client talking to the reference agent, and against any provider an adapter author points it at. It covers each invariant in section 3.6, the status codes in section 3.5 and the fixed-field rule for segments.

## **3.13 Compatibility and Migration**

The migrations add `external` to the VPC and segment type enums, the provider name on `vpcs`, and the provider spec on `network_segments`. A new table holds provider object state. The instance interface config gains an optional logical interface name, which existing rows don't carry. Existing VPCs and segments are not touched. Converting an existing `Flat` VPC to `External` is refused in v1 (open question 7).

## **3.14 Implementation Milestones**

Each step is its own pull request and leaves the tree working with no providers configured.

1. This document.
2. The contract: protobuf, trait, in-memory provider and conformance suite.
3. The gRPC client and server, and the reference agent.
4. The `External` VPC type and provider configuration.
5. External segments, held in `Provisioning` until the provider reports prefixes.
6. Endpoint naming at allocation, and pending External interfaces.
7. The reconcile loop for VPCs and segments, with the provider object table and garbage collection.
8. Endpoints and allocations in the loop, readiness, and the release gate.
9. The DHCP branch, relay targets and service prefixes.
10. REST: the External type, provider selection and status in the tenant API.

# **4. Technical Considerations**

## **4.1 Security**

NICo authenticates to each agent with mTLS and its workload identity, and the agent accepts only listed identities on top of the chain check. Fabric credentials stay with the agent, so compromising NICo does not yield them. Ownership is enforced by the provider: garbage collection only reaches objects the provider holds for NICo. Tenant authorization is unchanged, because tenants only reach provider-backed resources through NICo's existing VPC, segment and instance APIs, scoped to their organization. Provider handles and messages are never accepted from tenants.

## **4.2 Observability**

The manager exports, per provider: pass duration, calls and writes per pass (zero writes at steady state), errors by status code, and objects not ready. Logs carry the request id and the NICo object id. VPC, segment and instance status show the provider's state and message.

## **4.3 Scale**

A pass lists each object kind once per provider and writes only differences. If that becomes the bottleneck, a later change can reconcile only objects whose spec changed, with a slower full sweep for drift.

## **4.4 Acceptance Criteria**

These are #9843's Definition of Done, with the checks that show each one:

1. An operator defines a provider in configuration, and an External VPC can name it.
2. A tenant creates and deletes an External VPC, segment and instance endpoints through NICo APIs, and the provider ends with nothing left for them.
3. Families, delegated prefixes, overlap and peering work where declared, and are refused at the API where not.
4. With injected failures and lost responses, a restarted Core and an unavailable agent, the provider ends with one object per NICo object and no leaked allocations. Every change for one intent carries the same request id.
5. After release, the endpoint is observed isolated before the host reboots into provisioning, and reassignment to another tenant gets new allocations.
6. A tenant cannot see or attach to another organization's External VPCs or segments.
7. Existing ETV, FNN and Flat tests pass unchanged.
8. A real fabric integration shows provisioning, connectivity, isolation, peering, release and reprovisioning.
9. The conformance suite passes against the in-memory provider and the reference agent.

# **5. Alternatives Considered**

**NICo programs switches directly.** One system fewer, but NICo would become a fabric controller and inherit switch drivers and NOS lifecycle for every vendor.

**The provider owns tenant intent.** Nothing to build in NICo, but placement, DHCP, PXE and inventory stay in NICo, so isolation would rest on another system's tenancy model and the audit trail would be split.

**State controllers call the provider directly.** The InfiniBand partition controller does this with UFM. One loop per provider keeps ordering, retries and failure scope in one place, and keeps provider latency out of the state controllers.

**Event-driven calls only.** Lower latency, but events are lost across restarts and cannot repair drift or collect orphans. Events can be added later as a trigger for an early pass.

**In-process plugins per provider.** No network hop, but vendor code and credentials would run inside NICo and be tied to its release cycle and language.

# **6. Relationship to Other Work**

- **#9843.** The tracking issue this document designs.
- **#982 (modular SDN).** This is the switch-managed slice of that direction, with NICo keeping intent and the provider realizing it.
- **`Flat` (#1522).** `Flat` stays as it is. `External` is the type for sites that want NICo to drive the fabric through a provider.
- **#8864 (VPC lifecycle events).** Events would help a provider react sooner. The reconcile loop gives a path that does not depend on never missing one.
- **ResourcePoolBackend (#7129).** Remote backends behind a contract with conformance checks. This design uses the same shape for networking.

# **7. Open Questions**

1. **Provider definition.** Configuration only for v1, or also an API object, as #9843 allows?
2. **Provisioning network.** Should NICo's existing provisioning path stay as is for hosts that use External VPCs, or should the provider also own an endpoint's provisioning state?
3. **Identity evidence.** Should NICo pass what it observes (LLDP neighbors reported by Scout, learned MACs) with an endpoint so the provider can check cabling, or does identity rest on the agreed identifiers only?
4. **IPAM gap notes.** #9843 refers to gap notes for delegated IPAM. What do they cover beyond section 3.7?
5. **Overlap and translation.** What does NICo need to model for overlapping aggregates and address translation between peers, and what stays opaque in the provider? Hosts that boot from NICo need site-unique addresses in v1.
6. **Security groups.** Reuse NICo's network security groups as the intent, with applied state reported per target, or a provider-specific policy?
7. **Flat to External.** Is an in-place change worth supporting for sites that already run `Flat` VPCs on hand-configured switches?
8. **Packaging.** Contract, manager, in-memory provider, reference agent and conformance suite in this repository, adapters outside it. Is that the split maintainers want?
