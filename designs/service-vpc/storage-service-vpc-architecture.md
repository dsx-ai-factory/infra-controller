# Storage Service VPC Architecture

GitHub Issue: [#1939](https://github.com/dsx-ai-factory/infra-controller/issues/1939)

## Revision History

| Version | Date | Modified By | Description |
| :---: | :---: | :---- | :---- |
| 1.0 | 2026/09/11 | bcavnvidia | Initial |
| 1.1 | 2026/09/22 | bcavnvidia | Added GitHub issue link |
| 1.2 | 2026/12/14 | bcavnvidia | Updated to match the delivered implementation |

**Goal:** Storage client services (NVMesh, CMX, etc.) connect tenant instances to storage targets through DPUs.

## Definitions

- **VPC:** Virtual Private Cloud. An isolated logical Layer-3 network and routing domain.
- **FNN:** NICo's production Layer-3 VPC networking model. It realizes VPCs as isolated VRFs using VNIs and route-target-based route import and export.
- **NICo:** NVIDIA Infrastructure Controller, the control plane responsible for bare-metal and DPU lifecycle management.
- **NSG:** Network Security Group. A collection of ingress and egress policy rules attached to a VPC or instance and rendered as data-plane ACLs.
- **SF:** Scalable Function. A lightweight DPU function that exposes a network interface to a DPU service without using a host-facing PF or VF.
- **Instance DPU:** A physical DPU assigned to the consumer instance whose service attachment is being activated or terminated.
- **CNI:** Container Network Interface. The Kubernetes plugin contract used to configure a pod's network interfaces.
- **NAD:** NetworkAttachmentDefinition. A namespaced Kubernetes resource describing a secondary pod network and its CNI configuration.
- **GUA:** Global Unicast Address. An IPv6 address intended to be globally routable.
- **ULA:** Unique Local Address. An IPv6 address from `fc00::/7` intended for private internal communication rather than routing over the public Internet.

**Out of scope:**

- How the tenant host sees a block device.
- Authorization for using a service. NICo provides primitives for registering and attaching services. Launch Layer owns tenancy, authorization, and VPC ownership checks.
- Bump-in-the-wire and transparent firewall services that require multiple network connections, such as F5 and Check Point.

---

## Usage requirements

- FNN networking:
  - DPF-managed hosts.
  - FNN VPCs selected for service activation.
  - FNN tenant and target primary VPCs on participating DPUs.
- A configurable, fixed number of service-VPC slots is provisioned on each participating DPU.
- A separate configured limit reserves and bounds active or terminating service-facing interfaces on each DPU.
- A non-zero `service_vpc_slot_count` is mutually exclusive with `site_global_vpc_vni`. Prefer static configuration validation, with activation-time rejection as defense in depth.

## Assumptions

- A participating DPU belongs to only one consumer tenant at a time. Tenancy is external to the NICo extension-service API.
- Planned extension-service support for DPF Helm charts lands before this work.
- DPF Helm extension services use one stable V1 whose definition is replaced in place; `version_ctr` remains revision and concurrency state rather than an attachable service version. Kubernetes Pod services remain natively multi-versioned, but Service VPCs do not support that service type. The whole-definition update contract remains unchanged: the update request uses a presence-bearing wrapper whose present vector is the complete desired service-interface definition; present empty removes the definition, while omission is accepted for older clients only when the stored vector is already empty and never preserves a nonempty definition. Service-interface requirements are eligible to change only while no active or terminating attachment references the service and remain subject to the existing service-type and lifecycle update rules. The chart-provided `serviceID` remains immutable and is projected unchanged to `DPUService.spec.serviceID`. Adding, changing, or removing service-interface requirements does not change workload identity. NICo-owned per-interface network identity remains stable for its extension-service UUID and ordinal.
- A changed physical DPU topology requires releasing the instance before allocating a replacement instance.
- The registration and activation APIs use vectors for forward compatibility, but the MVP supports at most one service-VPC interface per service.
- A VPC is not persistently classified as a service VPC. Any eligible FNN VPC may be selected when a service is activated.
- Operators or a higher-level provisioning system own VPC-level IPv4 and IPv6 prefix allocation, including non-overlapping delegation across NICo deployments. Service activation does not create a VPC-level prefix.
- Service-pod address configuration requires a platform-owned, family-specific NAD. IPv4 uses a DPF-installed DHCP CNI implementation; IPv6 uses NICo's `nico-service-vpc-ipam` executable on the DPU host.

---

## High-level design

One logical VPC is exposed through two attachment modes: a normal target VF on storage servers and a hidden SF on consumer DPUs.

**Storage service servers live in two VPCs.** They have a PF in their normal or primary VPC and a normal VF in the VPC used for storage traffic.

**Storage clients use a hidden service interface.** On each participating consumer DPU, an SF is placed in a local VRF realization of the VPC selected during service activation. By default, that VPC cannot also be used by a tenant-OS-facing PF or VF on the consumer instance. Operators may explicitly permit overlap through the API TOML policy below. The SF remains hidden, but with overlap the VPC is also accessible through the separately configured host interface. The diagram shows the default, isolated configuration.

![One logical VPC with two attachment modes: tenant PFs and VFs, and hidden service SFs in the consumer DPU's VRF](attachment-modes.png)

### Lifecycle overview

| Phase | Behavior |
|---|---|
| DPU provisioning | NICo creates a fixed number of empty attachment slots. Each contains a deterministically named HBN SF/interface, indexed VPC bridge, and DHCP-facing interface. These slots are not VPCs. |
| Service registration | The service declares whether it needs service-VPC connectivity and its required address family. NICo creates one service-side DPUServiceInterface per declared interface and one slot-specific patch-interface and dormant-chain pair for every potential slot. No VPC is selected. |
| Service activation | The instance request supplies the service ID and corresponding VPC ID. After validating every participating DPU, NICo reuses the slot already bound to that VPC or allocates a free slot, persists attachment lifecycle in `instances.extension_services_config`, persists the resolved endpoint in `instances.network_config.service_interfaces`, materializes its `/31` or `/127` through the existing network-allocation records, and applies the labels that schedule the service and activate the selected service-interface and chain pair. |
| HBN and DHCP reconciliation | The NICo DPU agent places the selected slot interface in the requested VPC's VRF, configures the HBN peer address, and publishes the endpoint's exact reservation. Before the service container starts, the family-specific NAD configures the service-side interface: IPv4 through DHCP CNI and the DPU-local DHCP server, IPv6 through `nico-service-vpc-ipam` and the agent's reservation lookup. |

![Lifecycle: DPU provisioning, service registration, activation with capacity and slot checks, and reconciliation](lifecycle-assembly.png)

The slot assignment is local to each DPU. The same VPC may use slot 0 on one DPU and slot 1 on another. There is no cluster-wide or tenant-wide slot identity.

### How are services deployed?

- **Server:** a normal workload on an instance spanning its primary VPC and the VPC used for storage traffic.
- **Client:** a DPF Helm-backed extension service placed on the consumer's DPUs by NICo-owned node labels.

The service's DPUService uses a generic, immutable extension-service-UUID-derived Kubernetes placement selector. Each dormant chain additionally uses a selector derived from the extension-service UUID and potential slot. Activation applies the generic extension-service label and the label for the locally resolved slot. These Kubernetes selectors do not replace or derive `DPUService.spec.serviceID`.

### How are routes learned?

Shared VPC membership imports routes through the existing same-VPC VNI and route-target behavior; no per-service route programming is required.

> **Warning:** external VPCs get routes injected through the same-VPC VNI. An external-tier VPC also receives a default route on its route target, so a hidden service VRF for that VPC imports the default route and is therefore not default-routeless.

---

## Service registration and activation

### Registration contract

Registration declares the service's network requirements, not a VPC identity.

```rust
pub enum ServiceVpcAddressFamily {
    Ipv4,
    Ipv6,
}

pub struct ServiceVpcInterfaceRequirement {
    pub address_family: ServiceVpcAddressFamily,
}

pub struct ExtensionServiceConfig {
    // Other extension-service fields are omitted.

    /// Empty when the service needs no service-VPC connection.
    /// The MVP accepts at most one entry.
    pub service_vpc_interfaces: Vec<ServiceVpcInterfaceRequirement>,
}
```

For the MVP:

- zero entries means the service needs no service-VPC connection;
- one entry means the service requires one IPv4 or IPv6 connection;
- more than one entry is rejected as unsupported;
- dual-stack service interfaces are out of scope and may be added later as an additive address-family value.

For each enabled address family, the NICo DHCP Helm chart owns a raw NAD that attaches the service-side interface through OVS CNI. The IPv4 NAD invokes the DPF-installed DHCP CNI implementation; the IPv6 NAD invokes `nico-service-vpc-ipam`. The provider's service container receives a configured interface and does not need to contain or run a DHCP client.

An IPv6 requirement may be registered before IPv6 service-VPC support is enabled. NICo defers its registration-time DPF network resources and rejects activation before allocation or persistence until the corresponding NICo implementation is available and operators enable IPv6 for the deployment. Before enabling it, operators verify the host-installed IPAM executable and the distinct platform IPv6 NAD. NICo trusts the API TOML declaration as described under “Operator-managed family support.” Adding the IPv6 NAD does not modify or restart existing IPv4 attachments. An image-provided address client does not bypass the implementation gate.

NICo assigns each registered service interface a stable, system-owned, locally administered MAC address. The address is stable by `(service_id, interface_ordinal)` and is not caller-controlled. DPF applies it to the service-side interface, and DHCP CNI presents it to the DPU-local DHCP server without requiring a provider-specific client-ID contract.

For an enabled address family, registration creates one service-side DPUServiceInterface per declared interface and one slot-specific patch DPUServiceInterface and dormant DPUServiceChain for every potential slot up to `service_vpc_slot_count`. Registration does not select or modify a VPC. When a previously unavailable family is enabled, NICo reconciles the deferred registration-time resources before allowing activation.

### Activation contract

The instance activation request supplies a vector of VPC IDs corresponding positionally to the registered interface requirements. The MVP accepts at most one VPC ID.

Before allocating any slot or address, NICo validates the entire request:

- the VPC-vector length equals the registered service-interface count;
- each VPC exists and supports service attachments;
- each VPC is FNN;
- the request satisfies the configured tenant-OS/service VPC overlap policy across the entire consumer instance, including interfaces on different DPUs;
- each VPC has an eligible configured VPC prefix for the required address family with capacity to allocate an IPv4 `/31` or IPv6 `/127`;
- every participating DPU must resolve to a supported deployment before its family is checked (the pre-existing fallback from unrecognized nonempty DMI product names to BF3 is deferred);
- NICo implements the requested family, the site supports the service-VPC topology, and every participating DPU’s deployment enables the family in API TOML;
- the required registration parents have converged;
- `site_global_vpc_vni` is not enabled;
- every instance DPU has sufficient active-service-interface capacity for the complete request.

NICo never silently falls back to another address family. Validation completes before NICo allocates slots, reserves prefixes, persists the attachment, programs DPU-local DHCP desired state, or applies DPU labels.

### Operator-managed family support

Operators declare supported service-VPC families through the NICo API TOML setting `dpf.deployments.<name>.service_vpc_enabled_address_families`. It is parsed by the existing API startup configuration path; registration and activation consume the resulting settings, not TOML. The typed list accepts `"ipv4"` and `"ipv6"`; omitted and empty mean that deployment does not enable the family. If no supported deployment enables a family, new/deferred registration resources remain disabled. Ordering is irrelevant; duplicate or unknown entries are configuration errors. The initial enabled deployment lists only `"ipv4"`.

Dormant registration parents are global and do not identify a target deployment. For registration only, a family enabled by any supported deployment permits projection of the global graph. This does not authorize the service on another deployment. Activation must reject unknown or family-disabled targets before allocation or persistence. BF4 classification uses persisted DPU product data and exact `"CX9"` presence in the current Expected Machine declaration. The [BF4 reclassification support limit](../../docs/provisioning/expected-machine-interfaces.md#change-bf4-deployment-class) applies: generic BF4/Astra reclassification of existing DPF-ingested hosts is unsupported until a qualified transition reconciles NIC hardware configuration, persisted Astra DPA interfaces, DPF resources, and the allocation hold. Managed-host reset is insufficient. Preserve exact CX9 presence when editing existing hosts. This support limit is not enforced by Expected Machine edit APIs and introduces no runtime durable installed-deployment identity requirement. The independent unrecognized nonempty DMI-to-BF3 fallback is deferred. Admission does not query Kubernetes to infer deployment or capability state.

Enabling a family declares that operators installed and qualified its CNI runtime (DHCP CNI for IPv4, `nico-service-vpc-ipam` for IPv6) and matching platform NAD in the correct DPU cluster/namespace with the agreed configuration and fixed 9,000-byte service-VPC MTU. Operators verify that prerequisite before enabling the setting. NICo trusts the declaration and does not detect CNI versions, probe runtime support or observe raw NADs for admission. NAD identity follows the configured platform contract, while the service-VPC MTU is not site-configurable; ordinary owned DPF resource reconciliation and deployment diagnostics remain in place. This declaration does not guarantee successful CNI operation or attachment readiness.

NICo’s implementation gates still apply: listing ipv6 cannot enable the family before its registration and complete activation implementation is delivered. Disabled declarations remain persisted and may resume with the same identity after a supported family is enabled. Resolve settings for every participating DPU’s deployment; an unknown deployment or a disabled family rejects new activation before allocation or persistence. Operators keep API replicas consistent through the existing restart/rollout procedure; this setting introduces no dynamic reload or DPU reprovisioning requirement.

Disabling a family on one deployment blocks new activation there. Removing it from every supported deployment also blocks new/deferred global registration projection. Accepted attachments, already projected parents, unchanged retries and cleanup remain preserved. Disabling a family does not delete NADs or stop CNI. Shared infrastructure may be removed only after all consumers finish cleanup and new registration references are prevented. Hardware qualification and operator installation checks remain release prerequisites.

### Tenant-OS VPC overlap policy

The API TOML exposes an optional boolean, defaulting to `false`:

```toml
[dpu_config]
allow_service_vpc_tenant_overlap = false
```

With the key omitted or set to `false`, NICo rejects instance creation, service activation, host-network updates, and combined configuration updates that introduce a tenant-OS/service VPC conflict on the same consumer instance. The check covers every tenant-OS-facing PF/VF across all of its DPUs. It includes retained current and pending host-network state and active or terminating service endpoints; requesting removal does not permit a new conflicting use before cleanup completes. Rejection returns `FAILED_PRECONDITION` before resource allocation or persistence. Normal target-server VFs on another instance remain supported.

Setting `dpu_config.allow_service_vpc_tenant_overlap = true` permits the same VPC in both roles. This operator policy applies to the API deployment, with no per-instance or per-request override. It relaxes only this overlap check: FNN, platform, address-family, capacity, allocation, `site_global_vpc_vni`, and lifecycle requirements still apply. Service SFs remain hidden and use VPC-only NSG policy; normal host PF/VFs retain instance-over-VPC NSG precedence. When both modes use the VPC on one DPU, they share its VRF while keeping separate interfaces and policies.

Load the setting with the API process configuration and apply it consistently across API replicas. Changing it does not change slot/SF/BAR inventory or require DPU reprovisioning. Changing `true` to `false` prevents new conflicting bindings; it does not tear down or stop reconciling previously accepted overlap. Unchanged bindings, idempotent retries, unrelated edits, and removal remain allowed. A new attachment or host-interface binding is checked even when that VPC already overlaps. Operators restore complete separation by removing the existing conflicting bindings and waiting for normal cleanup.

### Persisted attachment and network state

The MVP separates service lifecycle, resolved endpoint networking, and allocation occupancy:

| State | Persisted source |
|---|---|
| Service attachment identity and lifecycle | `instances.extension_services_config` |
| NICo-owned per-DPU service endpoint state | `instances.network_config.service_interfaces` |
| Address-allocation occupancy and capacity | Existing `network_segments`, `network_prefixes`, and `instance_addresses` records |

```rust
pub struct InstanceExtensionServiceConfig {
    pub id: Option<Uuid>,
    pub service_id: ExtensionServiceId,
    pub version: ConfigVersion,
    pub dpu_target: Option<DpuTarget>,
    pub removed: Option<DateTime<Utc>>,
}
```

ID-aware writers assign a UUIDv4 when they create an attachment. Attachments serialized before the field existed may omit it and decode as `None`; current writers preserve that absence through retries, termination and cleanup rather than inventing an identity. An ID-less attachment cannot own service-interface endpoints. Networked activation therefore requires a present attachment ID, while existing nonnetworked attachments remain valid without a backfill or read-time synthesis.

The existing `instances.network_config` JSONB column gains a separate, system-owned collection:

```rust
pub struct InstanceNetworkConfig {
    /// Existing host-interface state. Its current caller and automatic
    /// resolution semantics are unchanged.
    pub interfaces: Vec<InstanceInterfaceConfig>,

    /// NICo-owned hidden extension-service endpoints.
    #[serde(default)]
    pub service_interfaces: Vec<InstanceServiceInterfaceConfig>,

    // Other existing fields are omitted.
}
```

`InstanceServiceInterfaceConfig` is a dedicated internal type rather than a host PF/VF interface with an optional attachment ID. Each entry represents one `(attachment_id, interface_ordinal, dpu_id)` endpoint and records:

- the attachment ID and registered interface ordinal;
- the DPU ID and locally resolved slot index;
- the activation-selected VPC ID;
- the parent VPC-prefix and generated network-segment and network-prefix references;
- the allocated IPv4 `/31` or IPv6 `/127`;
- the stable, NICo-controlled service-interface MAC address;
- the internal correlation UUID.

The implementation may factor allocation fields shared with `InstanceInterfaceConfig` into a common internal type, but service endpoints remain in their own collection because they have different ownership and lifecycle semantics.

The caller supplies VPC IDs during activation but never supplies service-interface entries, slot indices, link prefixes, MAC addresses, or DPF placement labels. NICo creates and updates those values.

External instance-network requests and responses omit `service_interfaces`. Existing network updates modify only the host-interface portion of `network_config`; NICo reloads and preserves the current system-owned service interfaces. Conversely, service activation and cleanup do not modify caller-owned host-interface state.

Activation and termination update `extension_services_config`, `network_config.service_interfaces`, and the corresponding normalized allocation records in one transaction. When both JSONB columns change, NICo bumps both `extension_services_config_version` and `network_config_version`. Optimistic-concurrency conflicts must prevent either operation from overwriting the other.

The database state transition for a single service activation or termination request is atomic across all DPUs assigned to that consumer instance. NICo validates and prepares every endpoint change for the instance before committing, and failure for any instance DPU aborts the request's complete transaction. Operations for other instances, including attachments of the same service, are independent transactions. DPF, DHCP, and HBN reconcile only after the commit and may temporarily converge on only a subset of that instance's DPUs. NICo retains the persisted desired state, withholds readiness, and retries reconciliation; it does not attempt distributed rollback across PostgreSQL and Kubernetes.

Service deletion is blocked while an active or terminating attachment references the service. VPC deletion is blocked while an active or terminating service interface or its normalized allocation records reference the VPC.

---

## DPU-local slot allocation

The slot is a local VPC-to-HBN attachment point. Within one DPU:

```text
same VPC   ⇒ same slot
same slot  ⇒ same VPC
```

Two services selecting the same VPC on a DPU share the already-bound SF and bridge and do not consume two slots. They retain separate service-side interfaces, chains, DHCP reservations, and link prefixes.

Slot reuse does not eliminate service-facing SF consumption. Before selecting slots or allocating addresses, NICo counts active or terminating service interface endpoints on every instance DPU. It rejects the complete activation with `RESOURCE_EXHAUSTED` if:

```text
current_active_or_terminating + requested_interfaces
    > max_active_service_vpc_interfaces_per_dpu
```

The check and attachment persistence are serialized. Capacity is released only after the corresponding endpoint cleanup has been observed complete.

Allocation for each DPU proceeds as follows:

1. Find all active or terminating endpoints for the DPU and requested VPC.
2. If any exist, reuse their slot after verifying they agree.
3. Otherwise collect the distinct slots occupied by active or terminating endpoints on that DPU.
4. Reject the activation if all configured slots are occupied.
5. Allocate the lowest free slot and persist it with the attachment.

Slot occupancy is calculated from active or terminating entries in `instances.network_config.service_interfaces`. Because a participating DPU belongs to one allocated instance, that instance's network configuration contains every endpoint needed to determine the DPU's occupied slots. A separate attachment table is unnecessary for the MVP.

Allocation and termination must serialize reading occupied slots, selecting or releasing a slot, updating `network_config.service_interfaces`, and creating or deleting the associated normalized allocation records. Any corresponding attachment-lifecycle change in `extension_services_config` occurs atomically in the same transaction.

A slot remains reserved for its VPC until the final local attachment using that mapping has established chain isolation and completed DHCP and HBN removal, as described under Readiness and cleanup.

---

## IP addressing

IPv4 and IPv6 are first-class alternatives in the MVP rather than separate implementation phases. The service registration selects exactly one required family for each declared service-VPC interface.

Service-link addresses come from configured prefixes belonging to the activation-selected VPC. The hidden VRF is a local realization of that VPC and does not have a separate address pool.

### IPv6

For IPv6 service connectivity, the activation-selected VPC must already have an eligible configured IPv6 `VpcPrefix` with capacity to allocate `/127`s. The prefix may be ULA or GUA. NICo does not generate or assign the VPC-level IPv6 prefix. Each active DPU endpoint receives a unique `/127` allocated from the configured prefix through the existing VPC-prefix allocator.

In a sharded site, each NICo deployment must receive a non-overlapping prefix delegation for its local allocations. For example, an operator may assign a ULA `/48` to the logical VPC and configure a distinct `/64` from it in each deployment. Same-VNI routing provides connectivity between those delegated prefixes but does not coordinate IPAM.

The same allocatable parent prefix must not be configured independently in multiple NICo deployments unless a shared external allocator coordinates their endpoint allocations.

### IPv4

Each active DPU endpoint receives a unique `/31` allocated from an eligible configured IPv4 prefix belonging to the activation-selected VPC.

### Allocation invariants

- NICo is the authoritative allocator for endpoint link prefixes beneath the VPC prefixes configured in its deployment and persists each canonical link prefix.
- A link prefix is unique within its VPC and address family.
- Service-link allocations use the deployment's existing VPC-prefix allocation, reservation, and capacity accounting, preventing collisions with other local allocations from the same parent prefix.
- Every service-link allocation is materialized through the existing generated `network_segments`, `network_prefixes`, and `instance_addresses` records. `network_config.service_interfaces` records endpoint ownership and references those allocations; it is not a separate unaccounted address pool.
- Host-network updates and deallocation preserve service-interface allocations. Only service cleanup or instance release may remove them.
- No separate service-link pool type is required.
- Cross-deployment uniqueness comes from non-overlapping parent-prefix delegation or a shared external allocator, not from NICo's deployment-local allocation lock.
- A deterministic hash of `(attachment_id, dpu_id, address_family)` may select an allocation candidate, but persisted reservations are authoritative.
- Candidate selection and collision checking occur under VPC-scoped allocation serialization.
- If any endpoint candidate collides, NICo retries before exposing the attachment.
- The set of DPU endpoints is fixed when the instance is allocated.
- The link prefix is immutable while the attachment exists.
- The prefix remains reserved until chain isolation is established and removal of the DHCP reservation and HBN peer address is acknowledged.

The HBN and service addresses are derived from the canonical `/31` or `/127` using an established host-bit convention.

![Link-prefix allocation from the selected VPC's prefix, delivered to HBN and to the service pod through the family's CNI IPAM](address-allocation.png)

### Delivering the link configuration

For every active endpoint:

- NICo allocates and persists the exact IPv4 `/31` or IPv6 `/127`;
- NICo establishes a stable, NICo-controlled MAC address for the service-side interface;
- the NICo DPU agent configures the peer address on `iface_svc_<slot>`;
- the agent publishes an exact reservation containing the MAC address, service-side address, prefix, and HBN gateway;
- DPF attaches the service-side interface with the assigned MAC address through the family's platform-owned raw NAD, whose IPAM obtains that exact reservation and configures the pod interface;
- both sides derive their addresses using the same host-bit convention.

The DHCP server's fixed slot-facing interfaces continue to use their IPAM-disabled DPUServiceNAD. The raw service-VPC NADs are used only for extension-service pod interfaces.

One DHCP-facing DPUServiceInterface is pre-created for each configured slot and connected to the corresponding `br-svc-<slot>`. The DPU-local DHCP server uses that interface to serve the service pods connected to the slot. Service reservations are available only through these slot-facing interfaces; existing host DHCP interfaces retain their current behavior.

Several service attachments may share one slot, so IPv4 DHCP reservations are selected by `(receiving slot interface, client MAC)` rather than by the slot alone, with the MAC taken from `chaddr`. IPv6 does not use DHCP: `nico-service-vpc-ipam` reads the registered MAC from the CNI arguments and looks up the reservation through the agent's local socket, against the agent's currently accepted configuration. An absent reservation fails CNI `ADD` so pod setup retries; IPAM `DEL` does not contact the agent.

The same registered service interface uses the same MAC on different DPUs. This is valid because each service-side Layer-2 domain terminates locally on its DPU and must never be bridged between DPUs.

For IPv4, DHCP CNI installs the service address, `/31` mask, and HBN gateway returned by the DPU-local DHCP server. HBN's VRF owns overlay routes learned through route-target imports; DHCP does not copy those routes into the service namespace. For IPv6, the IPAM result supplies the `base+1/127` address and an explicit `::/0 via base+0` route; HBN router advertisements stay disabled and Neighbor Discovery resolves the peer. These service-side routes to HBN are independent of whether the selected VPC's routing profile imports an upstream default route into the hidden VRF. The family-specific NAD supplies the fixed 9,000-byte interface MTU.

Readiness is withheld until the DPU has acknowledged the network generation containing the reservation and HBN peer configuration. The DHCP portion of that acknowledgement means the DPU-local DHCP server completed persistence and reload of the replacement configuration; it does not mean a lease was acquired. DPF NVIPAM is not used for service-VPC interfaces; the CNI IPAM obtains only the address already allocated and reserved by NICo.

**Platform dependency:** IPv4 requires the DPF release that installs DHCP CNI on DPU nodes, the NICo DHCP Helm chart's platform IPv4 NAD, and a DPU-local DHCP server that supports exact, multi-client slot reservations. IPv6 requires the `nico-service-vpc-ipam` executable, which the DPU agent's init container installs on the DPU host, and the chart's distinct platform IPv6 NAD.

![IPv6 delivery: the NICo IPAM executable looks up the reservation by MAC through the agent and applies base+1/127 with ::/0 via base+0; HBN holds base+0/127 and Neighbor Discovery runs without router advertisements](ipv6-delivery.png)

### Address-family trade-offs

| | Advantages | Limitations |
|---|---|---|
| IPv6 | Large allocation space and support for operator-managed ULA or GUA prefixes through the existing `VpcPrefix` model. | Requires IPv6 throughout NICo, HBN, and the relevant network paths, the host-installed `nico-service-vpc-ipam` executable, a platform IPv6 NAD, and non-overlapping prefix delegation across shards. Route aggregation requires automation. NVMesh cannot use its native multipathing in the MVP. |
| IPv4 | Supported by existing clients and avoids the NVMesh IPv6 limitation. | Allocates one `/31` (two IPv4 addresses) from the selected VPC per service attachment and DPU. |

---

## ACLs, NSGs, and routing

### Default ACL behavior

Without an NSG, the VPC's default policy allows its configured VPC prefixes, including service-link addresses allocated from them.

### NSG precedence

NSG behavior is determined by the interface attachment mode, not by persistently classifying the VPC:

- normal host PFs and VFs, on target or consumer instances, retain existing instance-over-VPC NSG precedence;
- hidden service SFs are not host instance interfaces and use only the NSG of the VPC selected by the activation;
- an absent VPC NSG on a hidden service SF does not fall back to the consumer instance NSG;
- host quarantine overrides both paths.

Each DPU reports the VPC NSG it applied to each service interface, and NSG propagation status counts active service interfaces toward their VPC, including VPCs used only by services.

![NSG precedence by attachment mode: quarantine overrides both; service SFs use only the selected VPC's NSG](nsg-precedence.png)

### Routing profiles

NICo honours the routing profile of the activation-selected VPC without imposing a tier constraint. An external-tier VPC's default route is therefore imported into its hidden service VRF.

`site_global_vpc_vni` remains unsupported because it forces VRFs to share one VNI and destroys the required isolation. A non-zero `service_vpc_slot_count` must fail static configuration validation when `site_global_vpc_vni` is enabled. Activation also rejects the combination as defense in depth.

---

## How does the client know the server IP?

The service's Helm chart or pod configuration contains its storage target address or addresses. Their allocation and advertisement are owned by the service provider, not NICo. They may be ordinary addresses on target instances or service-provider-managed anycast addresses, using the family declared by the service registration.

---

## Managed host network configuration

`ManagedHostNetworkConfigResponse` returns `service_interfaces` alongside normal network interfaces. Each entry represents one actual service attachment endpoint on the receiving DPU.

NICo renders these entries from `instances.network_config.service_interfaces` and resolves the service ID through the referenced attachment in `extension_services_config`. The persisted internal collection and the rendered managed-host collection have separate wire types even though they carry related state.

The entry carries the complete resolved FNN state required for the selected VPC:

- VPC ID and VNI;
- VPC prefixes;
- peer prefixes and peer VNIs;
- effective VPC and interface routing profiles;
- effective VPC NSG;
- MTU;
- attachment and service IDs;
- local `slot_index`;
- IPv4 `/31` or IPv6 `/127` link prefix;
- stable, NICo-controlled MAC address;
- internal correlation UUID.

It omits host-facing fields such as function type, VF ID, host IP, SVI, FQDN, and boot URL.

While a primary DPU uses the Admin network, its response omits service interfaces; they return with the Tenant response. Secondary and service-only DPUs keep receiving their service interfaces while using Admin.

Two service entries using the same VPC on a DPU repeat the same `slot_index` but retain their distinct attachment IDs and link prefixes.

---

## DPU-side implementation

The NICo DPU agent processes `service_interfaces` using the existing FNN resolution for VRFs, routes, ACLs, NSGs, peer VNIs, and MTU.

For each local `(slot_index, vpc_id)` group, HBN configures one pre-created `iface_svc_<slot>` in one VRF. Every attachment endpoint in that group contributes its HBN-side `/31` or `/127` address to the shared interface.

For each attachment endpoint, the agent also programs an exact reservation into the DPU-local DHCP server. The reservation is associated with the DHCP-facing interface for the selected slot and keyed by the service interface's stable MAC address. Multiple reservations may therefore coexist on one slot interface. The DHCP server answers only IPv4 clients for these reservations; the agent serves IPv6 reservations to `nico-service-vpc-ipam` through its local socket.

Removing one attachment removes only its address and client plumbing. Remove active service configuration from the shared slot interface only after its final local service endpoint leaves. Retain the VPC VRF, routes, and loopback while any local service or host interface still uses them, including host interfaces admitted under the overlap policy. Normal host PFs and VFs are not changed by this service-interface rendering; service-slot reuse still waits for the cleanup observations below.

---

## DPF implementation

### Service-pod NADs

The NICo DHCP Helm chart creates one platform-owned raw NAD for each enabled service-VPC address family. Each NAD attaches a service-side SF through OVS CNI with the fixed 9,000-byte MTU. The IPv4 NAD delegates address configuration to DHCP CNI; the separately named IPv6 NAD uses `nico-service-vpc-ipam`. Enabling one family does not replace the other's NAD or reconfigure its pods.

The DHCP server's own slot-facing DPUServiceNAD remains separate and keeps IPAM disabled.

### Slot provisioning

The deployment configuration exposes:

```text
service_vpc_slot_count: u32
max_active_service_vpc_interfaces_per_dpu: u32
```

Both settings default to zero. The initial enabled-deployment configuration uses five slots and permits five active or terminating service-facing interfaces per DPU. The second limit counts endpoints, not distinct VPCs: services sharing a slot still count separately.

`additional_managed_sf` remains independent generic SF headroom and is not used as the service-interface admission limit.

NICo deterministically generates HBN interface and bridge identities for indices `0..service_vpc_slot_count`, such as `iface_svc_0` and `br-svc-0`. For every slot, NICo also creates a DHCP-facing DPUServiceInterface and connects it to the indexed bridge. The existing DPU-local DHCP DaemonSet receives these fixed slot interfaces. Operators configure the count, not individual interface names.

The operational target is approximately five slots per DPU. The exact value is site-configured. Increasing it changes HBN's SF/interface inventory and requires HBN redeployment and DPU reprovisioning.

Changing `max_active_service_vpc_interfaces_per_dpu` or `additional_managed_sf` changes the SF commitment and requires DPU reprovisioning even when the serialized flavor and hash remain unchanged. Astra uses `DPUFlavorTemplate`, and NICo does not detect template-only drift.

Capacity validation uses:

```text
S     = service_vpc_slot_count
A_max = max_active_service_vpc_interfaces_per_dpu
X     = additional_managed_sf
B_hbn = HBN interfaces consumed before service-VPC slots
B_sf  = SF commitments consumed before service-VPC resources

B_hbn + S <= 32
B_sf + 2 × S + A_max + X <= configured and supported SF capacity
```

The `2 × S` term consists of one HBN-facing SF and one shared DHCP-facing SF per slot. Each active or terminating service interface consumes one additional SF. Bridges, patch ports, and chains do not independently consume SFs. NICo adds the per-Pod `nvidia.com/bf_sf` request for declared interfaces to the service's `serviceDaemonSet.resources`, keeping any larger valid caller value; the chart must render it into the consuming container.

The resulting SF count must also fit the BAR capacity supported by the selected platform and firmware. BF3 GB200 requires an explicit check that the calculated requirement does not exceed its fixed `PF_TOTAL_SF=128`.

With the default non-intercept topology, generic BF4 has `B_sf=28` (BF3 and BF3 GB200 have 27, giving 42). Five slots and an active interface limit of five therefore require at least 43 SFs on generic BF4 before generic headroom:

```text
28 + (2 × 5) + 5 = 43
```

The existing BF3/generic-BF4 non-intercept `pf_total_sf_reserved=30` default cannot support that enabled configuration and must be increased accordingly. With positive slots, `max_sf_per_pf` (default 126) caps the generated `PF_TOTAL_SF` on BF3 and both BF4 profiles.

[#9760](https://github.com/dsx-ai-factory/infra-controller/issues/9760) implements Astra code parity. Its base SF commitment is 40 without intercept topology or `17 + 2V` with one configured PF and `V` VFs, plus `2*S + A_max + X`. Astra ignores `pf_total_sf_reserved` and uses `max_sf_per_pf` (accepted default 126) as its ceiling when slots or independent headroom are positive. Qualify the effective SF/BAR envelope before deploying positive Astra `S`, `A_max`, or `X`, even with an empty family list. Qualify CNI/NAD support separately before family enablement, and explicitly reprovision and verify inventory before activation. Astra also requires `dpf.deployment_scoped_service_interfaces=true`. Code parity does not establish hardware qualification.

### Resource matrix

| Scope | Resources or state |
|---|---|
| Per enabled service-VPC address family in the DPU cluster | Platform-owned raw NAD using OVS CNI, with DHCP CNI for IPv4 or `nico-service-vpc-ipam` for IPv6 |
| Per configured slot, realized on every participating DPU | Deterministically named HBN SF/interface, indexed VPC bridge, HBN-side patch/interface, DHCP-facing DPUServiceInterface, and its connection to the indexed bridge |
| Per `(service_id, interface_ordinal)` at registration | Service-side DPUServiceInterface/template |
| Per `(service_id, interface_ordinal, potential_slot)` at registration | Slot-specific patch DPUServiceInterface, dormant DPUServiceChain connecting it to the indexed bridge, and a selector matching the interface/slot activation label |
| Per active or terminating attachment in `instances.extension_services_config` | Attachment ID, service ID, and removal state |
| Per active or terminating endpoint in `instances.network_config.service_interfaces` | Attachment ID, interface ordinal, DPU ID, selected VPC, resolved slot, link prefix, allocation references, stable MAC address, and correlation UUID |
| Per service-link allocation in the normalized network tables | Generated network segment and prefix plus the corresponding instance-address allocation |
| Per active endpoint in the DPU-local DHCP server | Exact reservation keyed by receiving slot interface and stable MAC, containing the service-side address, prefix, and HBN gateway; answered over DHCPv4 only |
| Per active endpoint during reconciliation | Generic service-placement label, service/slot chain label, DHCP reservation, and resolved HBN service-interface configuration |

The registration controller creates one dormant chain per potential slot only for services that declare a service-VPC interface. A chain whose selector matches no DPU remains inert.

Two services that select the same VPC on a DPU activate separate service-specific chains terminating on the same indexed bridge. They share the HBN SF, bridge, VRF, and DHCP-facing slot interface, but retain separate service-side interfaces, link prefixes, and DHCP reservations.

![Two services selecting the same VPC on one DPU share the slot's SF, bridge, VRF, and DHCP-facing interface](dpf-shared-slot.png)

### Activation labels

The caller does not provide node labels. After resolving the local slot, NICo derives and applies:

- the existing generic extension-service-UUID-derived label, `nico/extsvc-<uuid>=enabled`, that schedules the service workload;
- `nico/extsvc-<uuid>-if<ordinal>-slot<slot>=enabled`, which activates the matching dormant patch interface and chain.

Different DPUs for one attachment may receive different interface/slot labels because their local slot assignments may differ.

### DPF resource identity

NICo uses the existing `extsvc-<uuid>` DPUService name and derives the registration-time resources as follows:

```text
extsvc-<uuid>-if<ordinal>-svc
extsvc-<uuid>-if<ordinal>-slot<slot>-patch
extsvc-<uuid>-if<ordinal>-slot<slot>-chain
```

For every DPF Helm registration, the chart-provided `serviceID` is the immutable workload identity and is projected unchanged to `DPUService.spec.serviceID`, whether the registration is networked or unnetworked. NICo enforces case-insensitive uniqueness over that chart-provided value only. `extsvc-<uuid>` is used only for Kubernetes resource naming and ownership, placement, and activation identity. Adding, changing, or removing networking never changes workload identity.

The compact `extsvc` prefix is retained in resource names and dynamic activation-label keys so the canonical UUID, interface ordinal, slot, and role fit Kubernetes' 63-character name component limit. With no more than 99 configured slots, the longest formula supports interface ordinals `0..9999`; the MVP uses only ordinal `0`.

NICo applies these fixed metadata labels:

```text
nico/extension-service-id=<uuid>
nico/extension-service-interface-ordinal=<ordinal>
nico/extension-service-vpc-slot=<slot>
```

The slot label is present only on slot-specific patch interfaces and chains. Resource kind, DPUServiceInterface type, and deterministic name identify the resource role; a duplicate role label is unnecessary.

NICo locates DPF-generated per-DPU children using ownership metadata, these labels, and the DPU's propagated Node identity. It does not depend on an undocumented DPF child-name formula.

---

## Readiness and cleanup

Existing DPF Helm extension-service readiness is based on node-label convergence. Networked services retain that controller-convergence meaning but add the observations required to prove that NICo's service-network desired state has been realized. Readiness does not claim that the storage service or its targets are operational.

Changes to `network_config.service_interfaces` bump `network_config_version` and follow the existing managed-host network-configuration delivery and acknowledgement path. NICo reports an active networked attachment as `Running` for the current aggregate extension-service configuration only after all required DPUs satisfy the following conditions:

- the generic service-placement label and selected service/slot activation label have been applied to and read back from the DPUDevice;
- the endpoint's `ServiceChain` on the DPU's retained Node reports current `ServiceChainReconciled` and `Ready` conditions; service-side interface and patch observations do not gate readiness independently;
- the DPU has acknowledged the current `network_config_version`, proving that NVUE reached an applied HBN revision and that the DHCP server completed persistence and reload of the reservation update.

Workload Pod readiness, DHCP lease acquisition, CNI completion, post-apply HBN operational health, and end-to-end storage reachability do not gate `Running` in the MVP. They are service-health signals rather than evidence that NICo's desired configuration converged. A future DHCP applied-generation acknowledgement may strengthen the network gate without changing this readiness model.

The agent's change detector hashes every service-interface and DHCP-reservation field.

NICo propagates each DPU's `carbide.nvidia.com/dpu-machine-id` to its remote Node and retains the Node UID for the endpoint. Every generated chain selector requires that label to exist. Core reads the remote `ServiceChainSet`, `ServiceChain`, and Node objects with DPF-issued observer credentials configured per DPUCluster through `dpf.serviceVpcObserverClusters`.

When termination begins, NICo retains the attachment and endpoint tombstones, durably records a chain-selector exclusion (`NotIn`) for the departing DPU, removes the activation labels, and excludes the endpoint from rendered HBN and DHCP desired state. NICo reports the attachment as `Terminated` only after, on every required DPU:

- the labels are withdrawn;
- the remote `ServiceChainSet` reports `ServiceChainsReconciled` for its current generation with the exclusion applied, and a fresh read after that acknowledgement shows no target `ServiceChain` on the same Node UID;
- the DPU has acknowledged the network generation that removes the HBN peer address and the DHCP reservation.

Remaining service-side interfaces or patches do not block reclamation. A replaced Node or detected cleanup bypass is incomplete evidence and retains the allocations.

NICo then removes the endpoint entry and normalized allocation records and retains the exclusion. The service-slot binding remains reserved until the final local service attachment using the VPC satisfies the same cleanup conditions. Fixed slot interfaces remain provisioned. Any shared VRF, route, or loopback state still referenced by a host interface is retained even after the service slot is released. An unreachable DPU retains the allocations; cleanup never times out. The force-delete override `allow_delete_with_orphaned_dpf_crds` is the explicit administrative exit and is not cleanup evidence. The overlap admission setting does not change reconciliation or cleanup of accepted attachments.

---

## Service versioning

DPF Helm extension services have one stable V1. An update replaces that definition in place and increments `version_ctr` for revision and optimistic-concurrency tracking; it does not create another attachable service version. Kubernetes Pod services retain native multi-versioning, but they cannot declare Service VPC interfaces and are outside this design's activation path.

Updates continue to submit a complete definition through a presence-bearing interface wrapper: present empty removes the interface definition, and omission is accepted for older clients only when the stored definition is already empty rather than patching a nonempty stored value into the request. A requirement change is eligible only when no active or terminating attachment references the service and remains subject to the DPF Helm lifecycle update rules; an attachment reference makes the update fail with `FAILED_PRECONDITION`. Callers changing requirements must resubmit the complete Helm data. That update preserves the chart-provided `serviceID` unchanged in `DPUService.spec.serviceID`. Networking changes never change workload identity. The stable `(service_id, interface_ordinal)` MAC identity is retained while the service exists, including across an admitted requirement change.

An instance attachment is not edited in place: its server-owned ID (when present), service, stable V1 selection, selected VPCs, endpoints and allocations remain fixed. Repeating the identical member preserves that attachment; omission begins deletion, and a changed VPC selection is represented by deleting the old attachment and adding a distinct one under the lifecycle and capacity guards. Re-adding the same service and version while its service interfaces are still retained fails with `FAILED_PRECONDITION`. Old and new extension-service registrations may coexist during migration, select the same VPC, share its local slot/SF, and retain separate link prefixes and chains.

The shared attachment `version` field remains in the API and persisted shape, but a DPF Helm attachment selects V1. `version_ctr` tracks registration revisions, while `dpu_extension_service_version` remains a separate aggregate desired-configuration generation used for acknowledgement. Neither is another attachable service version.

The stable-V1 DPF Helm baseline landed before Service VPC activation and adds no version-removal issue, migration, merge edge or rollout transition to this work. Active or terminating attachments written without an ID remain valid nonnetworked state and preserve `None` through later writes. Every attachment created by an ID-aware writer receives a UUIDv4, but an outgoing writer may omit it again during a rolling upgrade; this is safe only while service-VPC activation remains disabled and no endpoints exist. Drain those writers before enabling activation. There is no attachment-ID backfill, required-ID CHECK constraint, UUIDv5 fallback or read-time identity generation.
