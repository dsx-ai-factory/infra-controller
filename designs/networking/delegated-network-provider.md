# Delegated Network Provider

## Software Design Document

Revision history: 0.1 (2026-11-30, Mehrdad Moradi), initial draft for review. 0.2 (2026-12-01), review fixes for segments and address families, peering removal, quarantine, port contracts, retries, termination and disabling.

# **1. Introduction**

NICo realizes tenant network isolation on the DPU today. ETV and FNN VPCs get their VRF, their gateway and their address enforcement from the DPU that sits in front of each host. Hosts without a DPU, or with their DPU in NIC mode, use the `Flat` virtualization type. A `Flat` VPC is real NICo bookkeeping (a VNI, segments, NSGs), but its data plane is `OperatorManaged`: whoever runs the switches has to configure them by hand or with separate automation, and nothing ties that work to the NICo instance lifecycle.

Many sites already run a controller for their switching fabric. Issue #982 asks for a modular mode where NICo coordinates with such a controller instead of owning the whole networking stack, and the direction discussed there is coexistence through a pluggable provider. NICo owns the orchestration contract and the desired state for network partitioning. The configured provider realizes it, without two systems fighting over the same objects.

This document proposes that provider boundary for switch-side enforcement. It has four parts:

1. A VPC virtualization type whose data plane is realized by an external provider and driven by NICo.
2. A small, versioned, vendor-neutral gRPC contract between NICo and a provider agent.
3. A level-triggered reconcile loop in NICo that derives desired state from its own database and converges the provider to it.
4. A set of safety invariants that live in the contract and are checked by a conformance suite, so they hold for every provider.

## **1.1 Purpose**

The goal is one shared design that NICo maintainers, fabric-controller vendors and site operators can build against. It keeps NICo the single source of tenant network intent (VPCs, segments, which host is in which VPC) and leaves rendering that intent onto switches to the provider. Every provider gets the same contract, so NICo core carries no vendor code. Safety comes from the contract itself: idempotent calls, explicit ownership, no partial application and an audit trail keyed by NICo request id. Everything is additive and off by default.

## **1.2 Definitions**

- **Provider.** An external system that programs the site fabric on NICo's behalf, for example a vendor fabric manager, an open source SDN controller or an in-house tool.
- **Provider agent.** A service run next to the fabric by the network operator. It implements the contract in this document and translates it for one provider. The controller-specific part of an agent is called an adapter.
- **Contract.** The `network_provider.v1` gRPC service defined in section 3.3.
- **VRF.** The provider's isolated L3 domain for one NICo VPC. A provider may implement it as a VRF, a bridge domain, a VLAN or anything equivalent.
- **Managed port.** A switch port facing a NICo-managed host that the provider is allowed to move between VRFs.
- **Quarantine VRF.** The provisioning network that holds every managed port not placed in a tenant VRF. It reaches NICo's DHCP and PXE services.
- **Witness.** Independent evidence that a managed port is cabled to the expected host: the LLDP neighbor the host reported, and the MAC addresses the switch learned on the port.
- **Port contract.** Per-attach constraints NICo declares for a port: allowed MACs and IPs, DHCP snooping, storm control, port isolation.
- **Capability.** A feature the provider declares through `GetCapabilities`. NICo never assumes a capability that was not declared.

## **1.3 Scope**

In scope:

* A new `VpcVirtualizationType` variant and a matching `DataPlaneKind`.
* The `network_provider.v1` contract, its error model, invariants and capability set.
* The NICo-side client, configuration and reconcile loop: create, attach, detach, drift repair, garbage collection and status.
* Observed port state on the machine, and instance readiness that waits for it.
* A provider agent library that handles transport, authentication and contract semantics, so an adapter only implements controller calls.
* An in-memory reference provider and a conformance suite that any provider can run.

Out of scope:

* Vendor adapters. They live outside this repository, owned by the vendor or the operator, and the conformance suite is how they prove they behave.
* Underlay configuration: fabric routing, BGP, MLAG, switch provisioning and NOS upgrades stay with the network operator.
* DPU-based realization. The DPU and DPF paths do not change.
* Tenant edge services (public IPs, NAT, load balancing). Those are tracked in #8988 and can reuse this boundary later.

### **1.3.1 Assumptions, Constraints, Dependencies**

* The site has a provider that can create isolated tenant networks, attach a switch port to one, and report what it created.
* NICo can learn which switch port a host is cabled to, from operator cabling data on the expected machine and from the LLDP neighbors Scout reports at runtime. Section 3.6 describes how witnesses guard that mapping.
* The provider agent is deployed and operated by the network operator and holds all controller and switch credentials. NICo holds only its own workload identity.
* NICo and the agent authenticate each other with mTLS, using NICo's existing SPIFFE identity on the client side.
* Nothing changes unless `[network_provider]` is enabled.

## **1.4 Requirements Summary**

### **1.4.1 Functional Requirements**

1. **FR-1.** A tenant can create a VPC of the new type and the provider realizes it without operator action.
2. **FR-2.** When an instance is allocated on a host, the host's managed ports move into the VPC's VRF. When the instance is released they return to the quarantine VRF.
3. **FR-3.** NICo refuses to attach a port whose witnesses do not match the expected host, and raises a machine health alert.
4. **FR-4.** NICo declares a port contract on attach, and the provider reports what it actually enforced.
5. **FR-5.** Drift on provider-owned objects is repaired on the next pass, and objects created for VPCs that no longer exist are removed.
6. **FR-6.** VPC and instance status show whether the network is programmed, where, and with which enforcement.
7. **FR-7.** NICo rejects at request time anything that needs a capability the provider has not declared, such as VPC peering, and says why.
8. **FR-8.** A port's membership never changes because of a transient provider error on its VPC.

### **1.4.2 Non-Functional Requirements**

1. **NFR-1.** Vendor neutrality: NICo core contains no controller-specific types, names or calls.
2. **NFR-2.** A provider outage or agent restart loses no intent, and a converged site makes zero provider writes per pass.
3. **NFR-3.** Every mutating call carries a NICo request id that the provider records on its downstream changes.
4. **NFR-4.** NICo never holds fabric credentials, and the agent acts only on objects it created plus the managed ports.
5. **NFR-5.** A change converges within one reconcile interval plus the provider's own render and deploy time.
6. **NFR-6.** An unreachable agent never blocks NICo startup, and a failure on one VPC never blocks the others.

# **2. System Architecture**

## **2.1 High-Level Architecture**

```mermaid
flowchart LR
  subgraph NICo
    API[nico-api<br/>VPC / segment / instance] --> DB[(Postgres<br/>desired + observed state)]
    NM[network provider manager<br/>reconcile loop] --> DB
  end
  NM -- "network_provider.v1<br/>gRPC + mTLS" --> AG
  subgraph Network operator
    AG[provider agent<br/>contract library + adapter] --> CTL[fabric controller]
    CTL --> SW[leaf / ToR switches]
  end
  HOST[bare-metal host] --- SW
```

Ownership is split three ways. NICo owns tenant network intent: VPCs, segments and which host is in which VPC. The provider agent, through its controller, owns rendering that intent onto the fabric: VRFs, bridge domains, gateways, port membership and port contract. The network operator owns the underlay. NICo never writes to the controller or the switches directly, and the agent never invents intent.

## **2.2 Component Breakdown**

* `crates/network` and `crates/api-model`: the new `VpcVirtualizationType` variant and `DataPlaneKind::ProviderManaged`. Capabilities are derived from the kind, like the existing types.
* `crates/network-provider-api` (new): the `network_provider.v1` protobuf and generated bindings.
* `crates/network-provider` (new): the `NetworkProvider` trait that NICo calls, the gRPC client, an in-memory fake, and the conformance suite.
* `crates/network-provider-manager` (new): the reconcile loop, started from `api-core` only when `[network_provider]` is configured. It persists VPC status and observed port state.
* `crates/network-provider-agent` (new): the server-side library (TLS, client allow-list, request ids, contract semantics) and a reference agent backed by the fake.

The dependency direction keeps the contract light enough for out-of-tree adapters:

```text
api-core
    -> network-provider-manager -> api-db -> api-model
                                -> network-provider -> network-provider-api
network-provider-agent -> network-provider -> network-provider-api
```

An adapter written in Rust depends on `network-provider-agent` and `network-provider` only. It never pulls in NICo's database layer. An adapter in another language implements the protobuf directly and runs the conformance suite against itself over the network.

# **3. Detailed Design**

## **3.1 Data Model**

The existing `DataPlaneKind` documentation already describes how to add a type: pick the closest kind, or add a new one when the layout is different. Here the host-facing layout matches `Flat` (NIC attachment, no SVI, VNI advertised), and what differs is who drives the data plane. That is a new kind:

```rust
pub enum DataPlaneKind {
    DpuOverlayL2,
    DpuOverlayL3,
    OperatorManaged,
    /// The VRF is realized on the fabric by an external provider through
    /// the network provider contract. NICo owns the intent and drives
    /// convergence; the provider owns rendering.
    ProviderManaged,
}
```

`ProviderManaged` uses the NIC fabric interface, allocates no SVI, does not use routing profiles and advertises its VNI to peers. A distinct VPC type is used, rather than a per-VPC flag on `Flat`, because every per-type behavior is derived from the virtualization type through `DataPlaneKind`, and a flag would bypass that derivation.

The schema and API changes are small:

* One migration: `ALTER TYPE network_virtualization_type_t ADD VALUE 'delegated'`.
* `VpcVirtualizationType::Delegated`, wire string `delegated`, and `DELEGATED = 7` in `forge.proto`, with the matching admin-cli argument.
* A capability profile next to `FLAT_CAPABILITIES`: `ProviderManaged`, `HostInband` and `Tenant` segments, IPv4 prefixes only, no SLAAC, and peering only with other `Delegated` VPCs (open question 5). IPv6 waits until the contract can carry a gateway per address family (open question 12).
* `VpcStatus` gains an optional `network_provider` object (programmed, nodes, operational state, observed time, opaque provider detail). It is additive JSON on the existing `status` column, so no table changes.
* The machine gains an observed network provider state: for each managed port, the VRF the provider reports and the enforcement it applied, with the observation time. Section 3.8 uses it.

VPC create and virtualization updates refuse `Delegated` unless `[network_provider]` is enabled, with a message naming the setting.

## **3.2 The VRF's Network**

Every field in the VRF intent comes from state NICo already owns. The VNI is the VPC's allocated VNI. Subnet and gateway come from the VPC's segments:

* When the VPC owns a usable `Tenant` segment (live, with a gateway prefix), the oldest one supplies the VRF-wide subnet and gateway, and the VLAN is sent as `0`, meaning the provider picks a leaf-local VLAN.
* Otherwise the VPC's `HostInband` segment supplies subnet, gateway and VLAN, which is the same network a `Flat` VPC uses today.

The choice is deterministic, so two passes never flip between segments: oldest first, then lowest id, IPv4 before IPv6.

Routed designs that terminate L3 at each leaf need a different subnet per leaf. The intent carries an optional map from leaf name to subnet and gateway, and the provider declares `leaf_subnets` if it can render it. NICo sends a non-empty map only to a provider that declares the capability, and otherwise fails that VPC's reconcile with a clear reason instead of rendering the VRF-wide gateway on every leaf. How a segment is bound to a leaf is open question 6.

The provider realizes only the networks NICo sends: the VRF-wide segment and the leaf-bound segments. An instance interface address must come from the segment realized on the host's leaf, which is the leaf-bound segment when that leaf has one and the VRF-wide segment otherwise. NICo refuses an allocation from any other segment of the VPC, with a reason that names the segment, and the VPC status lists the segments that are not realized. It also refuses a segment change that would move the segment realized on a leaf while instance addresses on that leaf come from the current one, such as adding the first `Tenant` segment to a VPC whose `HostInband` addresses are in use. An address can't end up on a network that has no gateway on the fabric.

## **3.3 Provider Contract**

`network_provider.v1` is a gRPC service. It speaks NICo's vocabulary only (VRF, port, membership, witness, port contract, route target), and no controller object names or shapes appear in it.

| RPC | Request | Semantics |
| :---- | :---- | :---- |
| `GetCapabilities` | none | Contract version, adapter identity and the capability set (section 3.5). |
| `EnsureVrf` | `VrfSpec` (name, NICo VPC id, subnet, gateway, VNI, VLAN hint, optional per-leaf subnets, peers), request id | Idempotent. Creates the VRF and what it needs (bridge domain, gateway, VLAN), or converges an existing one. Route exchange is converged to exactly the VRFs in `peers`, so a peering NICo no longer intends is withdrawn. A peer may name a VRF that doesn't exist yet; exchange starts once it does. A non-empty `peers` requires `peering`. No downstream write when already converged. |
| `DeleteVrf` | name, request id | Idempotent. Moves the VRF's ports to quarantine, then removes everything the agent created for it. |
| `ListVrfs` | none | Agent-owned VRFs with their NICo VPC ids. Input to garbage collection. |
| `SetPortMembership` | port, target VRF (empty means quarantine), previous VRF, witnesses, port contract, request id | Idempotent. Into a tenant VRF: evaluate witnesses, bind the port, apply the contract and return the enforcement applied. The same VRF with a changed contract re-applies the contract. Into quarantine: never refused. |
| `ListPortMemberships` | optional VRF filter | Every managed port with the VRF it is realized in and the enforcement the switch applies to it. Quarantined ports carry an empty VRF. |
| `GetVrfStatus` | name | Present, programmed, nodes, operational state and opaque provider detail. |
| `WatchEvents` | none (server stream) | Changes to agent-owned objects and managed ports, each with its originating request id or marked external. Optional, behind `events`. |

NICo maps status codes as follows.

| Status | Meaning | NICo behavior |
| :---- | :---- | :---- |
| `UNIMPLEMENTED` | The capability is not declared. | Reject the tenant request or skip the feature. |
| `FAILED_PRECONDITION` on `SetPortMembership` | Witness mismatch, or nothing learned on the port yet. | Leave the port where it is, raise a machine health alert, clear it when a later move succeeds. |
| `INVALID_ARGUMENT` | Malformed intent, including a port the provider doesn't manage. | Log it and surface it on the VPC status. |
| `PERMISSION_DENIED` | NICo's identity is not on the agent's allow-list. | Log it and surface it, without a retry storm. |
| `UNAVAILABLE` | Controller or agent failure, a downstream job that has not finished, or a request superseded by a newer one for the same port or VRF. | Scope the failure to that VPC or port and retry on a later pass. |

The package name carries the major version. An agent reports the version it implements, and NICo refuses to manage VPCs against an incompatible major version.

## **3.4 Contract Invariants**

Every provider must guarantee these, and the conformance suite checks each one:

1. **One VRF per port.** Every managed port is always in exactly one VRF, a tenant VRF or the quarantine VRF. Ports of hosts that are expected but not yet discovered sit in quarantine.
2. **Idempotency.** Every mutating call can be repeated with the same result, and a converged system makes no downstream writes.
3. **Ownership.** The agent owns every object it creates and nothing else. It never changes the underlay or objects other tools created. The one exception is the membership and contract settings of a managed port.
4. **Witnessed attach.** A move into a tenant VRF succeeds only when the declared witnesses match what the switch observes. A move into quarantine needs no witnesses.
5. **Atomic, ordered changes.** A membership change is never partially applied. For each port, and for the `EnsureVrf` and `DeleteVrf` calls of each VRF, the provider applies changes in the order it receives them. A newer request for the same port or VRF supersedes an earlier one that hasn't finished, which then never takes effect, so a stale job can't restore a withdrawn peer or move a released port back.
6. **Honest reporting.** `ListPortMemberships` reports where a port is realized on the switches, not where the provider's own database says it should be. A move that was recorded but failed to deploy is reported as not done. The returned `Enforcement`, and the enforcement in the listing, cover only what the switch enforces.
7. **Audit.** Every downstream change is tagged with the NICo request id that caused it.

Invariant 6 is the easiest one to get wrong. Many controllers write their source of truth first and deploy to the switch afterwards. If the deploy fails and the listing still shows the port as moved, NICo's diff sees nothing to do and the port is never fixed.

## **3.5 Capabilities**

A provider declares, and NICo relies only on what is declared:

* `contract_version` and `adapter`, for status pages and logs.
* `peering`: the provider exchanges routes between a VRF and the VRFs in its `peers`.
* `anycast_gateway`: a distributed gateway on every leaf that carries the VRF.
* `leaf_subnets`: the provider renders a different subnet and gateway per leaf.
* `vlan_translation`: the provider chooses the VLAN and NICo supplies only the VNI.
* `mac_limit`, `ip_source_guard`, `dhcp_snooping`, `storm_control` and `isolated_ports`: the port-contract primitives the platform enforces.
* `lldp_witness` and `mac_witness`: the witnesses the agent can evaluate.
* `events`: `WatchEvents` produces events.

NICo validates tenant requests against these at request time. A peering request against a provider without `peering` fails with that reason instead of failing later on the switch.

Quarantine is not a capability. Every provider holds unplaced ports in the quarantine VRF (invariant 1), because release, cleanup and discovery all happen there. A provider that can't do that can't support this VPC type.

## **3.6 Port Identity and Lifecycle**

```mermaid
stateDiagram-v2
  [*] --> Quarantine: port known to NICo
  Quarantine --> Tenant: instance allocated and witnesses match
  Quarantine --> Quarantine: witness mismatch (health alert)
  Tenant --> Quarantine: instance released, VPC deleted or no longer this type
```

A port's identity is the provider's name for it, for example `leaf1:Ethernet3`. NICo learns it from operator cabling data on the expected machine, carried over to the machine on ingestion. That lets the ports of hosts that are expected but not discovered yet sit in quarantine before their first DHCP request, which is what makes discovery possible at all on a fabric where unplaced ports are isolated. The initial proposal carries it as a well-known label; open question 4 asks whether it should be a first-class field.

The quarantine VRF is an ordinary NICo VPC of the new type, owned by the site's infrastructure provider organization and named in configuration. The same reconcile creates and repairs it. It relays DHCP to NICo and reaches PXE, so discovery, cleanup and re-provisioning all happen there.

On attach, NICo sends two witnesses with the move: the host's NIC MACs from its hardware inventory, and the LLDP neighbor Scout reported for that NIC in `machine_lldp_neighbors`. The provider compares them with what the switch has learned on the port. If a declared witness disagrees, or the switch has learned nothing on the port, the move is refused. A wrong cabling record can therefore never place a host in another tenant's network. It can only fail closed and raise an alert.

On release, the ports return to quarantine and the host can be cleaned and re-provisioned there.

## **3.7 Reconcile Loop**

The manager runs a level-triggered loop at a configurable interval (30 s by default), in the same shape as the existing InfiniBand and NVLink monitors. Each pass works like this:

1. Read every live VPC of the new type, its segments and the placement of instances on hosts. This is the desired state. It also covers the managed ports of expected hosts that haven't been discovered yet, which have no placement and so belong in quarantine. A VPC without an allocated VNI is skipped until it has one.
2. Call `EnsureVrf` for each VPC, including the quarantine VPC, with its full set of peers.
3. Read `ListPortMemberships` and diff it against the desired placement and port contract. Call `SetPortMembership` for each port whose VRF differs, or whose reported enforcement differs from what NICo expects, which is the declared contract limited to the provider's declared capabilities. A managed port the listing doesn't show yet is moved to quarantine, which is how the provider learns about it before the host's first DHCP request.
4. Read `ListVrfs` and call `DeleteVrf` for agent-owned VRFs whose NICo VPC is gone or changed type.
5. Call `GetVrfStatus` and persist it to `VpcStatus.network_provider`. Read `ListPortMemberships` again and write it to each machine as the observed port state, stamped with the time of that read.

Because desired state is recomputed from the database on every pass, creation, attachment, detachment, drift repair and garbage collection all go through one path, and an outage on either side loses nothing. `WatchEvents` can later trigger an early pass for lower latency, but it is never the source of truth.

Failures are scoped. An error on one VPC is logged against that VPC and the pass continues with the others. When a VPC's own reconcile fails, its placed ports are held exactly where they are for that pass: no attach, no detach and no move to quarantine. Without that rule, one transient error on `EnsureVrf` would send every host in the VPC to quarantine and bring them back on the next pass, which is an outage per error. A VPC that is gone, no longer of this type or not ready still releases its ports.

A failed `SetPortMembership` is remembered and re-issued on later passes with exponential backoff until it succeeds, even if the listing already shows the port where NICo wants it. This covers providers that cannot yet meet invariant 6 on their own. A retry is kept only for the placement and contract it was issued for. When the port's desired placement or contract changes, NICo drops the retry and the ordinary diff issues the new request. While the backoff runs, the ordinary diff also holds back writes for that port, so a provider whose deploys keep failing is not asked again on every pass. Witness refusals are the exception and are retried every pass, since the fix is usually on the cabling side. The retry state is in memory, so a restart forgets it; invariant 6 is what makes that safe.

The loop runs on one `nico-api` replica at a time, through the existing work lock manager. The contract is idempotent, so a second runner would not corrupt state, but it would double the provider traffic. Each pass uses one request id.

## **3.8 Instance Readiness and Status**

This follows the pattern in `docs/architecture/networking_integrations.md`. The manager stores the observed port state on the machine, and nothing else in NICo calls the provider. `InstanceStatus` gains a per-integration `configs_synced` for the network provider, derived by comparing the desired VRF and expected enforcement of each managed port with the observed ones, and it feeds the aggregate `configs_synced`. During initial provisioning, `WaitingForNetworkConfig` waits for it, so a tenant OS never boots into the quarantine network. After that, a port that drifts shows the instance as `Configuring` until it is repaired. On termination, an observation alone is not enough, because an attach issued before the release may still be finishing on the provider. The manager sends an explicit move to quarantine for each of the instance's ports, even when the listing already shows quarantine, and invariant 5 makes that move supersede any unfinished attach. The instance waits until that move has succeeded and a listing read after it shows the ports in quarantine. Only then is the host cleaned. That is one write per port per termination.

`VpcStatus.network_provider` is returned by the existing VPC APIs. It shows whether the VRF is programmed, on which leaves, since when, and the last error if the VPC is failing.

## **3.9 Configuration**

```toml
[network_provider]
enabled = false                  # default
endpoint = "https://network-provider.example:7443"
ca_file = "/etc/nico/network-provider/ca.pem"
client_cert_file = "/var/run/spiffe/svid.pem"
client_key_file = "/var/run/spiffe/svid.key"
timeout_secs = 30
run_interval = "30s"
quarantine_vpc = "provisioning"
```

The client channel connects lazily, so an unreachable agent never blocks startup. The client reads its certificate files when it is built, so the manager builds a new one when the workload certificate rotates. The section is named `network_provider` rather than `fabric`, so it cannot be confused with the InfiniBand settings (`ib_fabrics`). For development and CI, `backend = "fake"` selects the in-memory provider, which models VRFs and ports and never touches a switch.

The manager runs whenever the section is present. `enabled = false` refuses new `Delegated` VPCs and new allocations into existing ones, and the manager then only releases ports, so releases and terminations still complete. Remove the section only after the last `Delegated` VPC is deleted. Without the section the manager can't run, and a terminating instance on a `Delegated` VPC stays in its wait state with a status that says why, instead of being cleaned while its ports may still be in a tenant VRF. Core logs an error at startup when `Delegated` VPCs exist and the section is missing.

## **3.10 Provider Agent Library**

The agent library implements the server side of the contract: TLS with a client identity allow-list, request id propagation, capability enforcement (a call that needs an undeclared capability, such as non-empty `peers`, per-leaf subnets or `WatchEvents`, is answered `UNIMPLEMENTED` before the adapter is called, while port-contract primitives the platform can't enforce are applied as far as declared and left out of the returned enforcement), quarantine semantics and witness evaluation. An adapter implements the same `NetworkProvider` trait NICo calls, so the in-memory fake is both NICo's test double and the reference adapter. The reference agent binary serves the fake and is what NICo's integration tests and local development use.

## **3.11 Compatibility and Migration**

Existing VPC types, the DPU path and `Flat` do not change. The migration only adds an enum value. With the section absent, the new type is refused and the manager does not start. `Flat` VPCs are not migrated automatically. Converting a VPC between `Flat` and `Delegated` while it has instances is a possible later addition (open question 11). In the first version it follows the existing rule and is refused.

## **3.12 Implementation Milestones**

Each step is its own pull request and leaves the tree working with the feature disabled.

1. This design document.
2. The contract crate and the `NetworkProvider` crate: protobuf, gRPC client, in-memory fake and conformance suite. No existing crate changes.
3. The `Delegated` VPC type: enum, `DataPlaneKind`, migration, protobuf and admin-cli, refused unless enabled.
4. The reconcile manager: VRFs and peer sets, port and contract diff, hold on error, retry of failed port writes, garbage collection, status, witness alerts and the termination move. Started from `api-core` when the section is present.
5. Instance readiness: observed port state on the machine, `configs_synced`, the `WaitingForNetworkConfig` wait and request-time capability checks.
6. Operator surface: admin-cli output for VPC and machine provider state, configuration reference and a manual page.
7. REST: the new type and its status in the tenant API.
8. The agent library and the reference agent binary.

Vendor adapters stay outside this repository.

# **4. Technical Considerations**

## **4.1 Security**

NICo authenticates to the agent with mTLS and its SPIFFE identity, and the agent accepts only listed client identities on top of the chain check. All controller and switch credentials stay with the agent on the network operator's side, so compromising NICo does not yield fabric credentials. Ownership is enforced at the agent boundary, not by naming conventions: drift repair only touches agent-owned objects and managed ports. Attach fails closed on a witness mismatch, and the port contract lets the platform bind each port to its host's MACs and IPs where the hardware supports it. Every downstream change can be traced to a NICo request id.

## **4.2 Observability**

The manager exports pass duration, writes per pass (zero at steady state), errors by status code, witness refusals, held VPCs, pending port retries and VPCs not converged. Logs carry the request id, the VPC and the port. A witness refusal raises a health alert on the machine under its own source, and a successful attach clears it.

## **4.3 Scale**

A pass reads each object type once and writes only the differences. Port membership is listed once per pass, not per VPC. If that becomes the bottleneck, a later change can process only VPCs whose generation changed and keep a slower full sweep for drift.

## **4.4 Acceptance Criteria**

1. With the feature disabled, NICo behavior and all existing tests are unchanged.
2. The conformance suite passes against the reference provider and covers every invariant in section 3.4.
3. Reconcile tests show that create, attach, detach and delete converge, a converged pass makes no writes, injected drift is repaired, orphans are collected, and an agent outage delays convergence without losing intent.
4. A transient error on a VPC leaves its ports where they are, and a failed port write is re-issued until it succeeds.
5. A witness mismatch blocks attach, raises a health alert, and clears once resolved.
6. An instance on a `Delegated` VPC does not leave `WaitingForNetworkConfig` until its ports are observed in the tenant VRF.
7. Removing a peering withdraws the route exchange on the next pass, and a changed port contract is re-applied without moving the port.
8. A retry for an old placement is dropped when the placement changes.
9. Cleanup never starts before the termination move to quarantine has succeeded and a later listing confirms it.
10. With `enabled = false`, existing `Delegated` VPCs still release and terminate.

# **5. Alternatives Considered**

Coexisting with the fabric controller with no contract, each side owning half by convention, needs nothing built. It was rejected because two writers end up on the same objects, drift repair fights the operator, and NICo would need fabric admin credentials.

Having NICo program switches directly (NVUE, gNMI or a vendor API) removes one system. It was rejected because NICo would become a fabric controller and inherit switch drivers and NOS lifecycle, and every new NOS would be NICo work.

Letting the fabric controller own tenant intent, with tenants configuring networking there, adds nothing to NICo. It was rejected because placement, DHCP, PXE and inventory stay in NICo, so isolation would rest on another system's tenancy model and the audit trail would be split.

A per-VPC "managed" flag on `Flat` is a smaller change. It was rejected because it bypasses the derivation of behavior from virtualization type through `DataPlaneKind`.

Event-driven attach and detach alone would have lower latency. It was rejected because events are lost across restarts and cannot repair drift or collect orphans. Events can be layered on top of the reconcile, as in section 3.7.

An in-process Rust plugin per controller avoids a network hop. It was rejected because it puts vendor code and credentials in NICo's process and ties providers to NICo's release cycle and language.

# **6. Relationship to Other Work**

* **#982 (Modular SDN).** This is the switch-side slice of #982, following the coexistence direction discussed there, with NICo orchestrating intent and the configured provider realizing it.
* **#870 and `Flat` (#1522).** `Flat` gave zero-DPU and NIC-mode hosts a VPC model and anticipated SDN hooks on the switch side. This design is that hook, as a separate type so `Flat` keeps its meaning.
* **#6974 (DPF backend interfaces).** That work puts DPU lifecycle behind backend interfaces. This design does the same for tenant networking on the fabric. The contract does not assume where enforcement happens, and whether a DPF-backed provider fits it is left to that work.
* **#8864 (VPC lifecycle events for external controllers).** That request is the pull side of the same problem: an external controller learns about VPCs from NICo. The two fit together. Events are a useful trigger, and the provider contract gives a reconcile path that does not depend on never missing one.
* **ResourcePoolBackend (#7129).** It already separates integrated and remote backends behind a provider contract with conformance checks. This design follows the same shape for networking.

# **7. Open Questions**

1. **Type name.** Is `delegated` the right name for the VPC type, and `ProviderManaged` for the data plane kind?
2. **Quarantine scope.** One quarantine VRF per site, or one per rack or pod? How should its DHCP relay be configured to reach NICo?
3. **Witness freshness.** Should attach require a recent LLDP observation, or accept the last one recorded?
4. **Port identity.** Is a well-known label on the expected machine and machine acceptable to start with, or should the switch port be a first-class field next to the expected host NICs?
5. **Peering across types.** Should a `Delegated` VPC peer with `Flat` or DPU-backed VPCs, and which side owns the route exchange?
6. **Per-leaf subnets.** Segments carry no leaf binding today. Should a segment gain an optional leaf (or rack) attribute, rather than binding segments to leaves through VPC metadata?
7. **Tenant on the VRF.** `VrfSpec` carries no organization. Some controllers scope every object to a tenant and must map it in agent configuration today. Should `VrfSpec` carry the NICo organization id?
8. **Provider-allocated VNI.** `EnsureVrf` assumes NICo allocates the VNI. Some controllers allocate their own, so the VNI NICo advertises to peers would be wrong. Should `EnsureVrf` return the realized VNI, or should that be a capability? The ResourcePoolBackend remote pools may already cover this.
9. **Long-running operations.** Calls are synchronous under the client deadline, but some controllers run a render-and-deploy job that takes minutes. Today an adapter answers `UNAVAILABLE` and resumes the same job on the next pass, which metrics cannot tell apart from an outage. Should the contract have an explicit in-progress result?
10. **Packaging.** Contract, manager, agent library, reference provider and conformance suite in this repository, adapters outside it. Is that the split maintainers want, and is there a preferred home for community adapters?
11. **Adopting existing `Flat` VPCs.** Sites that already run `Flat` VPCs with hand-configured switches may want to hand them to a provider without releasing instances. Is an in-place `Flat` to `Delegated` change worth supporting, given that the provider then takes over VRFs the operator built?
12. **IPv6 and dual stack.** `VrfSpec` carries one subnet and gateway, so the first version accepts IPv4 prefixes only. Should the contract carry a subnet and gateway per address family?
