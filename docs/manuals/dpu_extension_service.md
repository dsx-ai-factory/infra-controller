# DPU Extension Service Management

DPU Extension Services let tenants deploy and manage custom workloads on the DPUs attached to their instances.

NVIDIA Infra Controller (NICo) allows you to do the following with DPU Extension Services:

* Create, update, list and delete reusable service definitions using REST API or admin CLI.
* Deploy one or more service versions to the DPUs attached to an instance.
* Upgrade or remove deployed services by updating the Instance configuration.
* Monitor deployment status of the extension services on the Instance through instance status report.

NICo supports two service types:

| REST `serviceType` | Definition in the `data` string | Deployment owner |
| --- | --- | --- |
| `KubernetesPod` | Kubernetes Pod manifest in YAML | DPU agent |
| `DpfHelmChart` | JSON-encoded Helm chart definition | DPF |

`DpfHelmChart` services require a DPF-managed host. `KubernetesPod` services
require a host that is not DPF-managed. Core rejects either incompatible
attachment with `FailedPrecondition`.

The [DPF Helm Chart Services](#dpf-helm-chart-services) section describes the
Helm lifecycle and placement contract. The Pod workflow and examples in the
remaining sections apply to `KubernetesPod` services.

The [`extension-service create`](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/extension-service/extension-service-create.md) and [`extension-service update`](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/extension-service/extension-service-update.md) references describe demand-driven DPF Helm chart registration and revision.

For service-facing VPC interfaces, follow [Service VPCs](#service-vpcs) for platform preparation, registration, attachment selection, readiness checks, and observed cleanup. For failures during enablement or use, refer to [Troubleshooting Service VPCs](../playbooks/service_vpcs.md).

## DPF Helm Chart Services

The site must have [DPF Enabled](dpf.md) before a `DpfHelmChart` service can be
created. Submit it through the same DPU Extension Service REST resource with
`serviceType: DpfHelmChart`. The `data` field remains a **string** containing
JSON, not an embedded object or a Pod manifest.

The Helm definition requires:

* `repoURL`: a non-empty Helm repository URL starting with `https://` or `oci://`.
* `chartName` and `chartVersion`: non-empty chart name and version strings.
* `serviceID`: an immutable workload identity, unique case-insensitively
  among active NICo-managed DPF Helm services.
* `deployInCluster`: explicitly `false`, selecting deployment on DPUs.
* `security`: an object with the required boolean `privileged` field.
  Optional `spiffe: {}` enables SPIFFE; omission or `null` disables it.

Optional `values` supplies chart-specific Helm values. NICo reserves
`values.serviceDaemonSet.nodeSelector` for placement and rejects a supplied
value. The chart must honor DPF's node-selector contract. Optional top-level
`serviceDaemonSet` accepts labels, annotations, resources, and update strategy.
Unknown fields in the typed definition are rejected. The
[Helm Chart Requirements](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/design/dpf-helm-chart-extension-services.md#30-helm-chart-requirements)
describe the chart contract and supported settings.

Set the immutable deployment policy when creating the service:

| `deploymentType` | Placement and instance attachment |
| --- | --- |
| `DemandDriven` (default when omitted or `null`) | Requires `dpuTarget`: `Primary` selects the host's primary DPU, `AllActive` selects DPUs used by instance networking, and `All` selects every attached DPU. Attach the service to instances through `dpuExtensionServiceDeployments`. |
| `Baseline` | Deploys to all DPUs managed by DPF, without instance attachment. Omit `dpuTarget`; baseline services cannot be attached to instances. |

Pre-provision chart-repository and workload image-pull Secrets at the site.
NICo rejects `credentials` and `observability` for `DpfHelmChart`; it does not
create, verify, rotate, or delete the referenced credentials. Follow
[Credential Pre-provisioning](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/design/dpf-helm-chart-extension-services.md#31-credential-pre-provisioning).

For example, send this body to
`POST /v2/org/{org}/nico/dpu-extension-service` to define a demand-driven
Helm service targeting the primary DPU. Replace the site UUID and chart
reference with your deployment's values, and use a unique `serviceID`.
The chart must satisfy the DPF contract described above. The escaped JSON
inside `data` is a string in the request body:

```json
{
  "name": "tenant-agent",
  "serviceType": "DpfHelmChart",
  "deploymentType": "DemandDriven",
  "dpuTarget": "Primary",
  "siteId": "60189e9c-7d12-438c-b9ca-6998d9c364b1",
  "data": "{\"repoURL\":\"oci://registry.example.com/charts\",\"chartName\":\"tenant-agent\",\"chartVersion\":\"1.0.0\",\"serviceID\":\"tenant-agent-v1\",\"deployInCluster\":false,\"security\":{\"privileged\":false}}"
}
```

Creation is asynchronous. Poll the
`GET /v2/org/{org}/nico/dpu-extension-service/{dpuExtensionServiceId}` resource
until the service status is `Ready` before attaching it to an instance. Core
rejects a new Helm service attachment in any other lifecycle state with
`FailedPrecondition`. To place this demand-driven workload, attach the returned
service ID and version through `dpuExtensionServiceDeployments`, then verify
placement and workload health as described below.

<Warning title="Service VPC interfaces in v2.5.0">
NICo v2.5.0 supports IPv4 attachments only. The REST examples below require [service configuration support](https://github.com/dsx-ai-factory/infra-controller/pull/10084) for `serviceVpcInterfaces` and [attachment support](https://github.com/dsx-ai-factory/infra-controller/pull/10156) for `serviceVpcIds`. Neither field is available in v2.5.0. Follow the [v2.5 rollout procedure](https://github.com/dsx-ai-factory/infra-controller/blob/v2.5.0/bluefield/charts/nico-dhcp-server/README.md#rollout) to verify the DHCP CNI DaemonSet and the IPv4 NetworkAttachmentDefinition before enabling admission.
</Warning>

To declare a Service VPC interface, add `serviceVpcInterfaces` to the create request, for example `"serviceVpcInterfaces": [{"addressFamily": "IPv4"}]`. The array accepts at most one entry, with `addressFamily` set to `IPv4` or `IPv6`, and only `DemandDriven` `DpfHelmChart` services accept a nonempty array. Omission, `null`, or an empty array creates no service network. In a `PATCH` request, `serviceVpcInterfaces` is the complete desired list: an empty array removes the service network, and omission or `null` resubmits the list that the REST API last recorded for the service. A service registered before the REST API supported `serviceVpcInterfaces` has no recorded list until the next Site inventory update. Until then, omission returns HTTP `400` if the service has an interface requirement. REST responses show the unrecorded list as `[]`, and sending that value can remove the service network, so wait for the update or send the list that Core reports. Changing the list requires a complete Helm definition in `data`, and NICo returns HTTP `412` while active or terminating Instance attachments reference the service. Service VPCs require Site Agent and Core versions that support them. [Service VPCs](#service-vpcs) describes site preparation and admission.

Helm services retain version number 1. API responses use the full
configuration-version string, `V1-T<timestamp>`. A definition update replaces
the complete JSON definition in that version and is accepted only when the
service is `Ready`. No-op updates are rejected. NICo reconciles changes
asynchronously through DPF; it does not create a new immutable
Pod-style version for each change. A definition change affects every instance
attached to that service; you cannot stage different versions per instance.
Workloads can run different definitions while the asynchronous rollout
converges. Rollback requires another definition update: when the service is
`Ready`, submit the previous complete JSON definition. If reconciliation
reports `Error` (`Failed` in Core), inspect the service status and controller
diagnostics; another definition update is rejected while it is not `Ready`.
Metadata-only updates do not request a DPF rollout. Remove instance attachments
before deleting the service.
Omit the version when deleting the service, or supply its full returned `V1-T<timestamp>` value. Bare `V1` is rejected. A successful response acknowledges the deletion request. The initial request records `Deleting`, and a retry while the service is already `Deleting` succeeds without changing the stored state. DPF resource cleanup continues asynchronously. Through Core and the admin CLI, the service record remains visible in service reads and lists while cleanup is pending or failed, and disappears only after Core records `Deleted`. Core retires version 1 immediately: version reads return no versions, the service lists no active versions, and `extension-service show-instances` returns `NotFound`. If cleanup fails and Core records `Failed`, a repeated delete request returns `NotFound`. Inspect the service status and controller diagnostics.

The REST API reports the deletion from its own service record. After a whole-service `DELETE`, that record reports `Deleting` until a Site inventory update after Core records `Deleted` removes it, or `Error` if Core records `Failed`. Its `version` and `activeVersions` fields are not cleared during deletion, and a version read returns HTTP `404`. A version-specific `DELETE` must match the full returned version string. For a DPF Helm service, it removes the REST record immediately, before DPF cleanup completes, and a retry returns HTTP `404`. If Core later records `Failed`, a Site inventory update restores the record with status `Error`.

For a demand-driven Helm service without a Service VPC interface requirement, instance deployment status `Running` means NICo applied the placement label. With an interface requirement, `Running` requires current placement and DPU network acknowledgement, plus converged DPF `ServiceChain` evidence for every Service VPC interface on its retained Node (the DPU's Kubernetes `Node`, matched by name and UID, that NICo recorded for that interface). It does not prove that the Helm release or workload is healthy. Check the DPF `DPUService`, Argo CD Application, and workload pods as well. The [DPF Integration Reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/design/dpf-helm-chart-extension-services.md) explains reconciliation and teardown.

[DPF Helm Attachment Status](#dpf-helm-attachment-status) describes the additional status and cleanup requirements for attachments with Service VPC interfaces. [Canary Verification](#canary-verification) lists the operator checks.

## Service VPCs

For v2.5.0, follow the [IPv4 rollout procedure](https://github.com/dsx-ai-factory/infra-controller/blob/v2.5.0/bluefield/charts/nico-dhcp-server/README.md#rollout). New IPv6 attachments are rejected even if the configuration accepts `ipv6`. Use the Admin CLI only on a test Site. Attachment updates require `--cloud-unsafe-op`, which can leave Core and the REST database out of sync.

Service VPCs connect demand-driven DPF Helm extension services to selected VPCs through hidden service-facing Scalable Functions (SFs) on tenant DPUs. NICo does not persist a service classification on the VPC. Select the VPC when attaching the service to an Instance. NICo allocates the Service VPC interfaces without adding them to the tenant's physical function (PF) and virtual function (VF) inventory. Host block-device presentation is outside this feature.

To enable Service VPCs, upgrade site components with admission disabled, then validate each address family on a canary before enabling it for other workloads. IPv4 uses the Dynamic Host Configuration Protocol (DHCP) Container Network Interface (CNI) plugin. IPv6 uses the `nico-service-vpc-ipam` IP address management (IPAM) executable on the DPU host, which supplies a reserved /127 address and an explicit Host-Based Networking (HBN) next hop for the Open vSwitch (OVS) CNI plugin to apply. Neither path requires a DHCP client in the service image. You can enable IPv4 alone, IPv6 alone, or both families.

Follow the [IPv6 runtime installation and rollback guide](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#ipv6-service-vpc-network) for plugin installation, reservation lookup, enablement, and rollback. Validate the component versions you deploy on the target hardware.

### Check Deployment Prerequisites

Record the Core, CLI, agent, DHCP server, HBN, DPF and custom resource definition (CRD), CNI, chart, firmware, OS, and hardware versions used for validation. Check that the service chart meets the [DPF Helm chart requirements](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/design/dpf-helm-chart-extension-services.md#30-helm-chart-requirements).

Qualify BF3, BF3 GB200, generic BF4, and BF4 Astra separately where deployed. Astra additionally needs separate DOCA Weave and `DPUFlavorTemplate` evidence. A parsed configuration or the accepted `max_sf_per_pf` default of `126` does not establish physical SF or PCIe Base Address Register (BAR) capacity.

Use [DPF Setup](dpf.md) and the [Quick Start](../getting-started/quick-start.md) for prerequisite installation. Every participating host VPC and Service VPC must use FNN. The site must set `dpf.enabled=true` and ingest hosts through DPF. Confirm management-cluster and DPU-cluster access, the required CRDs, and the shipped management and remote role-based access control (RBAC) before proceeding.

### Configure Capacity and Admission Separately

This section describes capacity and admission settings. Apply the capacity settings in step 6 of [Upgrade Site Components Before Admission](#upgrade-site-components-before-admission), after the agent, DHCP server, and HBN upgrades. If `service_vpc_slot_count` is already positive, an upgrade from a release without Astra Service VPC support applies those slots to Astra at the first incoming startup, as step 2 describes. Enable address families only as described in the runtime sections that follow. The [Core configuration reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#dpuconfig) describes capacity formulas and supported provisioning changes. `service_vpc_slot_count` and `max_active_service_vpc_interfaces_per_dpu` both default to zero. Each slot consumes one HBN SF and one DHCP SF. Each active or terminating Service VPC interface consumes another service-facing SF, even when several interfaces share the same VPC slot. `additional_managed_sf` is independent.

The following partial configuration reserves five slots and capacity for five Service VPC interfaces per DPU, with no additional headroom. With the default inventory, no intercept topology, and the default `dpf.dhcp_on_all_static_vfs = false`, it requires 42 SFs on BF3 and BF3 GB200, or 43 on generic BF4. The default pool of 30 is insufficient. Astra derives its own pool and ignores `pf_total_sf_reserved`. Apply this example only after qualifying the complete site's SF and BAR envelope.

```toml
[dpu_config]
service_vpc_slot_count = 5
max_active_service_vpc_interfaces_per_dpu = 5
additional_managed_sf = 0
allow_service_vpc_tenant_overlap = false

[dpf]
pf_total_sf_reserved = 43
```

Positive slots require `tenant_prefix_overlap_enabled=false` and an unset `site_global_vpc_vni`. HBN's total interface demand must fit within 32 interfaces. BF3 GB200 retains its fixed 128-SF profile and corresponding capacity checks. The configuration reference also describes intercept-topology formulas, deployment validation, and per-SF BAR sizes.

`dpf.deployments.<name>.service_vpc_enabled_address_families` defaults to `[]`. Accepted values are `ipv4` and `ipv6`. Duplicate and unknown values fail parsing. BF3 GB200 inherits the BF3 declaration. Generic BF4 and Astra have independent declarations. A family enabled on any configured deployment lets NICo create the shared DPF resources of registrations for that family. These resources carry no traffic until an Instance attachment activates them, and activation checks every target DPU's own deployment.

Family admission, capacity, overlap policy, and synchronization settings load at API startup. Apply consistent settings to every replica and restart them. Changing family admission or overlap policy alone does not reprovision DPUs or reload configuration dynamically.

With `allow_service_vpc_tenant_overlap` omitted or `false`, a new conflict between the VPCs of tenant OS interfaces and Service VPC interfaces fails atomically with `FAILED_PRECONDITION` across the complete Instance, including interfaces on different DPUs. Retained current and pending host references and active or terminating Service VPC interfaces count toward conflicts. Setting `allow_service_vpc_tenant_overlap=true` relaxes only this check. Service SFs stay hidden, but a tenant PF or VF separately placed in that VPC gives the OS connectivity. The check applies within one Instance. Tenant interfaces on a different Instance can use the same VPC.

Returning the setting to `false` blocks new conflicts while preserving accepted bindings, unchanged retries, unrelated edits, and removal. To restore complete separation, remove existing conflicting bindings and observe their cleanup.

### Minimal IPv4 and IPv6 Configuration for BF3 and Generic BF4

For an existing FNN site with BF3 and generic BF4 deployments, this example reserves one shared VPC slot and two Service VPC interfaces per DPU. It permits one IPv4 registration and one IPv6 registration to select the same VPC simultaneously. Each registration declares one family.

Merge the settings into the site's existing tables. Keep the site's existing `flavor_name`, `deployment_name`, and `node_label_key` values, and substitute the site's qualified BF3 BFB URL, BF4 OS ISO URL, and PSID-to-PLDM firmware map. The capacity example assumes the default 16-VF inventory, no intercept topology, `dpf.dhcp_on_all_static_vfs = false`, and `dpu_config.additional_managed_sf = 0`. Retain a larger SF pool if the existing inventory requires it.

During initial rollout, leave both `service_vpc_enabled_address_families` lists at `[]` until the [component upgrade](#upgrade-site-components-before-admission) and the pre-admission checks in the [IPv4 runtime](#install-and-verify-the-ipv4-runtime) and [IPv6 runtime](#install-and-verify-the-ipv6-runtime) procedures are complete. Those procedures then enable each family on canary deployments before the attachment checks. Restart every Core replica consistently when changing these settings. The following example shows the final enabled configuration:

```toml
tenant_prefix_overlap_enabled = false

[dpu_config]
service_vpc_slot_count = 1
max_active_service_vpc_interfaces_per_dpu = 2
allow_service_vpc_tenant_overlap = false

[dpf]
enabled = true
pf_total_sf_reserved = 32

[dpf.deployments.bf3]
flavor_name = "carbide-dpu-flavor"
deployment_name = "nico-deployment-v2"
node_label_key = "carbide.nvidia.com/controlled.node.v2"
bfb_url = "https://artifacts.example.com/site-qualified-bf3.bfb"
service_vpc_enabled_address_families = ["ipv4", "ipv6"]

[dpf.deployments.bf4_generic]
flavor_name = "dpu-flavor-bf4"
deployment_name = "dpu-deployment-bf4"
node_label_key = "carbide.nvidia.com/controlled.node.bf4"
service_vpc_enabled_address_families = ["ipv4", "ipv6"]

[dpf.deployments.bf4_generic.bluefield_software]
os_iso = "https://artifacts.example.com/site-qualified-bf4.iso"

[dpf.deployments.bf4_generic.bluefield_software.pldm_fw_bundle]
"MT_000000xxxx" = "https://artifacts.example.com/site-qualified-bf4.pldm"

[dpf.services.dhcp_server.extra_helm_values.serviceVpcNetworks.ipv4]
enabled = true

[dpf.services.dhcp_server.extra_helm_values.serviceVpcNetworks.ipv6]
enabled = true
```

With these assumptions, generic BF4 requires 32 SFs: 28 base SFs, two for the slot, and one for each of the two Service VPC interfaces. BF3 has 27 base SFs and requires 31. If the two registrations select different VPCs on the same DPU, use two slots and an SF pool of at least 34. Changes to slots or Service VPC interface capacity require DPU reprovisioning. Apply the [capacity rules](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#dpuconfig) for other inventories. Astra has its own deployment, SF calculation, and qualification requirements.

Keep `site_global_vpc_vni` unset at the TOML root. Reuse the site's FNN routing profiles and resource pools, with a named routing profile assigned to each tenant that owns a participating VPC. The participating host VPCs and selected Service VPC must use FNN. For this shared-VPC example, give the selected VPC eligible IPv4 and IPv6 prefixes with capacity for one `/31` and one `/127` per participating DPU. The IPv6 parent prefix must be shorter than `/127`. Each DPU carrying IPv4 service reservations also needs an IPv4 DPU loopback.

The following umbrella chart values enable Service VPC observer credentials. Merge them into the site's Helm values and list each participating DPUCluster once by name:

```yaml
nico-api:
  dpf:
    rbacCreate: true
    serviceVpcObserverClusters:
      - carbide-dpf-cluster
```

For the standalone Core chart, omit the `nico-api` key and use `dpf` as the top-level key. Complete the [observer credential checks](#install-and-verify-the-ipv4-runtime) before canary admission. For startup, attachment, traffic, or cleanup failures, refer to [Troubleshooting Service VPCs](../playbooks/service_vpcs.md).

### Upgrade Site Components Before Admission

1. Before starting Core for this rollout, remove every family that is not yet qualified from `service_vpc_enabled_address_families` for every configured deployment on every replica. For initial enablement, set each list to `[]`. Preserve families the site already admits. A configured family allows registration reconciliation to start immediately, before CNI and `NetworkAttachmentDefinition` (NAD) verification. Pause extension-service registration creates and updates, and Instance attachment changes, until the canary steps below permit them. Wait for in-flight operations for enabled families to finish. Declarations deferred in `Creating` do not need to finish before family enablement.
1. Before any startup publishes new positive Astra slots, make `dpf.dpu_service_sync_enabled=false` effective on every running replica, including replicas running the previous release, by restarting them. Alternatively, stop every replica still using `true`. Start incoming replicas with synchronization disabled. This site-wide setting also pauses background service synchronization for BF3 and generic BF4 deployments. An empty family list does not prevent mandatory HBN or DHCP updates. If `service_vpc_slot_count` is already positive and you are upgrading from a release without Astra Service VPC support, the first startup of the incoming release publishes those slots for Astra and returns the populated slot inventory to Astra DPU agents. Complete the following before that startup:

   * Verify that every DPU agent runs with `--dhcp-grpc-server`.
   * Drain affected Instances on Astra hosts.
   * Complete or recover every Astra provisioning or reprovisioning operation that uses the previous template. Those operations release their own maintenance holds even with synchronization disabled.

1. Stop replicas running earlier Core releases before starting incoming replicas, because their Instance updates can discard attachment IDs and service-network configuration. Core releases that report different Astra slot inventories can also repeatedly replace the DHCP listener configuration, including host listeners. Complete the database migrations and upgrade every Core replica before activating Service VPC attachments. Existing attachments without service networking can lack an attachment ID. To add a VPC selection to such an attachment, detach it and wait for its termination to finish. Update the registration's interface requirements if needed, wait for `Ready`, and then include the VPC selection in the reattachment request. No manual attachment-ID backfill is required.
1. Deploy compatible agent image and chart, DHCP server, and HBN artifacts before publishing new slots. In the upgrade with already-positive slots that step 2 describes, the first incoming startup publishes these service configurations together with the Astra slots. Affected Astra DPUs receive the configurations through the reprovisioning in step 6. The matching agent init container also installs the IPv6 IPAM executable while IPv6 admission is disabled, so verify the host installation prerequisites before updating it. Verify that the DPU agent runs with `--dhcp-grpc-server` (the shipped agent chart sets it) and that the DHCP server supports empty and populated service-reservation replacements. An agent without DHCP gRPC control rejects populated slot inventory and does not acknowledge the network configuration.
1. Drain any affected Instances not already drained in step 2. Astra requires `dpf.deployment_scoped_service_interfaces=true`. Complete the deployment-scoped `ServiceInterface` migration, and wait for the legacy `DPUServiceInterface` parents that have no node selector, and their finalizers, to disappear before NICo creates replacements. If deletion remains incomplete for 10 minutes, NICo logs an error and keeps waiting. The error does not mean you can bypass the wait.
1. Apply qualified capacity, redeploy HBN and DHCP as required, and reprovision affected DPUs. Count changes require reprovisioning even when the serialized flavor hash is unchanged. Astra requires explicit template reprovisioning and installed-inventory verification. Include Astra DPUs in the reprovisioning plan when nonzero global slot or SF settings are already configured, even if the TOML is unchanged. Follow the [Astra capacity and reprovisioning requirements](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#dpuconfig).
1. Verify actual SF inventory, per-deployment selectors, fixed bridges, mandatory-service convergence, and bound `d_iface_svc_<index>` DHCP listeners on every affected DPU. If you disabled `dpf.dpu_service_sync_enabled` in step 2, keep it disabled until these checks finish, then restore the intended setting consistently and restart Core.

For count reductions, detach affected Service VPC attachments and observe Service VPC interface cleanup before applying the lower count. Retain obsolete fixed `DPUServiceInterface` parents and slot NADs through reprovisioning. After every affected DPU stops using them, remove only those obsolete resources, wait for finalizers, and verify dependent child deletion.

### Install and Verify the IPv4 Runtime

Follow the DHCP chart's [Rollout](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#rollout), [Stable Platform Ownership](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#stable-platform-ownership), and [Values Precedence](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#values-precedence) contracts.

DPF's CNI installer must install compatible OVS and DHCP CNI binaries. NICo does not install or inspect them. The NICo DHCP chart owns the shared raw NAD and the node-local DHCP CNI daemon through the stable `nico-service-vpc` platform release. Enable that release through the top-level DHCP service configuration:

```toml
[dpf.services.dhcp_server.extra_helm_values.serviceVpcNetworks.ipv4]
enabled = true
```

Both chart family switches default to `false`. Omitting both top-level controls leaves platform ownership unmanaged. An explicit `true` enables that family's resources, and an explicit `false` lets Argo CD prune them. While either control is explicit, an omitted family uses its chart default of `false`. If you add IPv6 after an IPv4 canary, preserve explicit IPv4 enablement and its sibling values. These switches are independent of Core family admission. Deployment-owned DHCP releases cannot become additional owners through these values: Core forces explicit IPv4 enablement off and removes their IPv6 block. The stable release uses the chart packaged with Core, so its configured repository must contain that chart version.

Before admission, verify the following. Check the binary, daemon, and socket items on every eligible DPU:

* The stable `DPUService` is named `nico-service-vpc` and carries the `carbide.nvidia.com/platform-service: service-vpc` label, its Helm release name is `nico-service-vpc`, and every generated Argo CD Application is Synced and Healthy.
* No competing release owns `nico-service-vpc-ipv4` or `/run/vpc/cni/dhcp.sock`.
* Compatible `/opt/cni/bin/ovs` and `/opt/cni/bin/dhcp` binaries are installed, `nico-service-vpc-dhcp-cni` is ready, and the host daemon socket exists and is accessible.
* The raw `nico-service-vpc-ipv4` NAD is in Core's `dpf-operator-system` release namespace, with the expected Helm owner, `nvidia.com/bf_sf` resource annotation, OVS bridge `br-sfc` with interface type `dpdk`, CNI version `0.4.0`, DHCP socket, and fixed MTU 9000.
* Fixed-slot DHCP interfaces retain their separate IPAM-disabled `DPUServiceNAD` resources. Do not substitute DPF NVIPAM or another allocator.

The chart README supplies the exact NAD JSON and fixed-value validation. Core does not inspect CNI versions, raw NADs, or daemon readiness before accepting your family declaration. Core readiness and Helm `--wait` do not prove this convergence.

Before either family's canary, configure `dpf.serviceVpcObserverClusters` in the Core chart (`nico-api.dpf.serviceVpcObserverClusters` in the umbrella chart) for every participating DPUCluster. Its empty default creates no credential requests. Enable `dpf.rbacCreate` for Core's management-cluster permissions, or supply equivalent grants. The standalone Core chart defaults `dpf.rbacCreate` to `false`, and the setup script enables it when installing DPF. The DPU agent chart grants the remote observer's list permissions. Verify that each request's `status.targetClusterUID` matches the current DPUCluster unique identifier (UID), that `status.expirationTimestamp` is in the future, and that its `ServiceAccountReconciled` and `SecretReconciled` conditions are `True` with `observedGeneration` equal to the request's `metadata.generation`. Also verify that the Secret's `svc.dpu.nvidia.com/managed-by-controller`, `svc.dpu.nvidia.com/credential-request-name`, and `svc.dpu.nvidia.com/credential-request-namespace` labels identify the request, Core's ability to read the request and Secret, and the issued observer's remote lists using those actual identities. Administrator access or rendered RBAC alone does not establish this. Follow the [observer credential checks](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#ipv6-service-vpc-network). Keep admission disabled until this evidence is complete.

After these checks pass, restrict attachment writers to the authorized canary, enable IPv4 only on its qualified deployments, and restart every Core replica. The setting applies deployment-wide, including BF3's GB200 derivative, rather than to one Instance. Add the key to the existing `[dpf.deployments.bf3]` block. A written block must also keep its required `flavor_name`, `deployment_name`, `node_label_key`, and `bfb_url` keys:

```toml
[dpf.deployments.bf3]
# Keep the block's existing flavor_name, deployment_name, node_label_key, and bfb_url.
service_vpc_enabled_address_families = ["ipv4"]
```

Keep registration writes paused until configuration is consistent and registration reconciliation converges, then permit only canary writes. Accepted IPv4 declarations can progress from `Creating` to `Ready` with stable MAC references. Each DPU carrying IPv4 service reservations needs an IPv4 DPU loopback. Provider images need no DHCP client. Multus passes the persisted MAC address to the OVS CNI plugin, which applies it before DHCP IPAM runs.

### Install and Verify the IPv6 Runtime

Complete the [capacity settings](#configure-capacity-and-admission-separately) and the observer credential checks in [Install and Verify the IPv4 Runtime](#install-and-verify-the-ipv4-runtime) first. The observer checks apply to both families. Use an authorized non-Astra IPv6 canary target. Astra IPv6 requires separate Astra hardware evidence before admission. Keep registration writes and non-canary attachment writes paused throughout installation and admission changes. If this rollout already has an IPv4 canary, preserve its family admission and explicit platform values. Capture its NAD specification, daemon and service-pod UIDs, restart counts, and traffic before each component rollout.

Deploy the matching agent image and chart together. The image packages the ARM64 executable at `/usr/bin/nico-service-vpc-ipam`. The privileged agent init container installs it by atomic replacement, with mode 0755, into the agent chart's `serviceVpcIpam.cniBinDir` (default `/opt/cni/bin`). Override it through the DPU agent service's [`extra_helm_values`](dpf.md#helm-value-overlays). Installation runs even with IPv6 disabled, and installation failure prevents agent startup. Verify a writable destination that supports atomic replacement and synchronization, compatible host libraries, and actual CNI runtime discovery from that directory.

The shared NAD uses `/opt/forge/run/agent.sock`. Verify that the host CNI user can reach that same protected socket served by the containerized agent. A custom agent `certsDir` or local socket setting does not update the shared NAD. A different socket requires separately managed CNI configuration, because path changes do not propagate to the NAD.

On every eligible DPU host, as the user executing CNI, verify host execution and the advertised version. If `serviceVpcIpam.cniBinDir` is not the default, substitute the configured directory:

```bash
CNI_COMMAND=VERSION /opt/cni/bin/nico-service-vpc-ipam
```

Require JSON output reporting CNI `0.4.0`. This command does not contact the agent. Next, run the chart's [host reservation probe](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#host-reservation-probe) with a valid MAC address confirmed unused on that DPU. Require the specific `NOT_FOUND` result for no active Service VPC interface, rather than an arbitrary failed exit. Transport errors, unavailable accepted configuration, and an unimplemented RPC block admission.

Enable the IPv6 NAD through the same platform release. This example retains an IPv4 canary. Omit IPv4 enablement only when IPv4 is intentionally unused:

```toml
[dpf.services.dhcp_server.extra_helm_values.serviceVpcNetworks.ipv4]
enabled = true

[dpf.services.dhcp_server.extra_helm_values.serviceVpcNetworks.ipv6]
enabled = true
```

Restart every Core replica consistently. Verify Argo CD convergence and the distinct `nico-service-vpc-ipv6` NAD in the release namespace, with CNI `0.4.0`, OVS bridge `br-sfc` with interface type `dpdk`, MTU 9000, the `nvidia.com/bf_sf` annotation, and `ipam: {"type":"nico-service-vpc-ipam"}`. IPv6 alone creates no DHCP CNI daemon. Verify that any IPv4 canary's resources and traffic remain as intended. Unchanged chart rendering alone does not prove preservation across component upgrades.

Before resuming a deferred IPv6 registration, record its service ID and ordinal-zero MAC address using authorized read-only access to the `extension_service_interface_macs` table (`service_id`, `interface_ordinal=0`, `mac_address`). Public registration responses expose families rather than the persisted MAC address. After runtime and NAD verification, enable IPv6 only on canary deployments and restart every Core replica, retaining IPv4 where already qualified:

```toml
[dpf.deployments.bf3]
# Keep the block's existing flavor_name, deployment_name, node_label_key, and bfb_url.
service_vpc_enabled_address_families = ["ipv4", "ipv6"]
```

For IPv6-only qualification, use `["ipv6"]`. Permit only canary writes after all replicas agree. Confirm that deferred registration parents reach `Ready` with the recorded IDs and MAC addresses before attachment. For a new IPv6 registration, use the example in [Register and Attach a Canary](#register-and-attach-a-canary) with `--service-vpc-family ipv6` and a distinct name and `serviceID`. Then attach its returned ID and version to a VPC with eligible IPv6 prefixes. A single registration declares only one family. For a mixed-family Instance, use separate service registrations and repeat `--extension-service` for each.

IPv6 `ADD` makes one read-only reservation lookup by registered MAC address, with a 5-second connection and RPC deadline. For `2001:db8:42::10/127`, the result supplies `2001:db8:42::11/127` and `::/0 via 2001:db8:42::10`. An absent reservation fails setup for retry. An accepted configuration that withdraws the Service VPC interface makes the old reservation unavailable. `DEL` succeeds without contacting the agent or reclaiming Core allocations. `CHECK` validates the CNI version, MAC address, and reserved address and prefix in `prevResult`, not the actual interface state. OVS owns that check.

Verify that the allocated SF's driver selects the OVS kernel-netdevice path and invokes IPAM. The `interface_type: dpdk` setting alone does not establish delegation: the [OVS CNI plugin](https://github.com/NVIDIA/doca-platform/blob/15f1775b1baa453fa8d7f53082ece17f8f2bf091/internal/cni/dpf-ovs-cni/plugin/plugin.go#L479-L562) skips IPAM and Pod IP configuration for `vfio-pci`, `uio_pci_generic`, and `igb_uio` devices. A successful direct reservation probe does not prove OVS configuration or traffic.

Inspect the rendered workload update strategy after Helm values merge for both families. Qualify replacement ordering that avoids overlapping consumers of one Service VPC interface: DPF requires one matching Pod for `ServiceChain` selection, and surge replacements can share the same MAC address and reservation, or stall waiting for connectivity. Core does not enforce a no-surge strategy. `maxSurge: 0` with a valid nonzero `maxUnavailable` budget prevents intentional surge, but does not prove that old CNI teardown precedes replacement setup.

In addition to the checks in [Canary Verification](#canary-verification), verify the actual IPv6 /127 address, explicit default next hop, Neighbor Discovery without Router Advertisements, required `eth0` routes, and target traffic. If both `eth0` and the Service VPC interface (`svc0`) need an IPv6 default route, qualify routing-table isolation and egress selection. Exercise agent restart and retry, reservation withdrawal, reattachment with a changed /127 through a fresh sandbox and `ADD`, and a VPC-prefix routing change while the Pod remains running. Preserve IPv4 evidence throughout any mixed-family run.

### Register and Attach a Canary

Use a qualified chart that renders DPF's `serviceDaemonSet.resources` into the consuming container's requests and limits. NICo derives the minimum `nvidia.com/bf_sf` request from declared interfaces and retains larger valid requests. Verify the resulting Pod rather than calculating and supplying a minimum yourself.

Prepare live FNN host VPCs and Service VPCs with operator-managed prefixes. FNN VPC creation through the API requires an existing Core tenant with a named routing profile. This prerequisite does not impose consumer-tenant ownership on service attachment. Each Service VPC interface reserves one /31 for IPv4 or /127 for IPv6 from the selected VPC's eligible prefixes, so NICo reserves one link for each attachment, interface requirement, and DPU. An IPv6 VPC prefix must be shorter than /127 to be eligible, and the selected VPC's eligible prefixes together need enough free links. Delegated-prefix uniqueness still applies, and there is no family fallback. The service path uses a fixed 9000-byte MTU.

The following commands register a canary service, inspect it, attach it to an Instance, and check the attachment. They use illustrative IDs and chart coordinates. Substitute the qualified chart, existing tenant, returned service ID and version, selected VPC, and an Instance whose host is in the internal `Assigned/Ready` state. The attach command replaces the Instance's entire active extension-service list, and every omitted service begins termination. Use a dedicated Instance with no active extension services, or add an `--extension-service` selection for every attachment to retain. Configure the CLI's normal endpoint and credentials first. Through the REST API, use `serviceVpcInterfaces` when creating the service and `serviceVpcIds` in `dpuExtensionServiceDeployments`, as described in [DPF Helm Chart Services](#dpf-helm-chart-services) and [Deploy DPU Extension Services to an Instance](#deploy-dpu-extension-services-to-an-instance).

```bash
nico-admin-cli extension-service create \
  --name service-vpc-canary --type dpf-helm-chart \
  --tenant-organization-id fds34511233a \
  --dpu-target all-active --service-vpc-family ipv4 \
  --data '{"repoURL":"oci://registry.example.com/charts","chartName":"my-service","chartVersion":"1.2.3","serviceID":"service-vpc-canary","deployInCluster":false,"security":{"privileged":false}}'

nico-admin-cli extension-service show \
  --id 12345678-1234-5678-90ab-cdef01234567

nico-admin-cli --cloud-unsafe-op admin instance update-extension-services \
  --instance 23072a44-0eb6-4867-9c2d-c65130b7134c \
  --extension-service '{"service_id":"12345678-1234-5678-90ab-cdef01234567","version":"V1-T1720000000000000","service_vpc_ids":["abcdef01-2345-6789-abcd-ef0123456789"]}'

nico-admin-cli instance show 23072a44-0eb6-4867-9c2d-c65130b7134c
nico-admin-cli extension-service show-instances \
  --service-id 12345678-1234-5678-90ab-cdef01234567
```

Wait for the registration to reach `Ready` before attaching it. Inspect `Service VPC Interface Families` and `Lifecycle Reason`. A declaration remains `Creating` with a disabled-family reason when no configured deployment enables its family. Enabling a family resumes its deferred registration with the persisted IDs and MAC addresses.

`update-extension-services` replaces the entire active service list. Repeat `--extension-service` for every service to retain. Omitted services begin termination. The top-level `--cloud-unsafe-op <USERNAME>` option must precede `instance`. Its value (`admin` in these examples) is recorded in the Instance's `admin-cli-last-modified-by` label. Updates require the Instance's host to be in the internal `Assigned/Ready` state, which `nico-admin-cli managed-host show` reports as `State`, and the Instance to have no deletion request. In that state, `TENANT STATE` in `instance show` can still be `Configuring` or `Provisioning`, including while an attachment that you want to detach is not running. Updates use the configuration version that the CLI read. A concurrent change can cause Core to reject the request.

The CLI help states that `--cloud-unsafe-op` should never be used against a production site, and only when you understand the impact of inconsistencies with the cloud database that backs the REST API. On a site that uses the REST API, the REST database does not record an attachment added through the CLI until a later Instance inventory update reports it. Until then, any REST `PATCH` of that Instance, including one that omits `dpuExtensionServiceDeployments`, submits the REST database's attachment list to Core as the complete list. That terminates the CLI-added attachment, and it can also resubmit an attachment that was detached through the CLI. On such a site, make attachment changes through the REST API.

The registration family list and the attachment VPC list use matching ordinal order. The API accepts at most one interface requirement and one selected VPC. A new networked attachment must supply that VPC. On an existing active attachment, an omitted or empty `service_vpc_ids` preserves the selection, and a different selection is rejected. No caller supplies interface identities, MAC addresses, CNI settings, or NAD choices.

### Canary Verification

Correlate `Service ID`, `Version`, `Service VPC IDs`, and `Attachment ID` between the Instance output and `extension-service show-instances`. Instance output can omit the desired VPC during removal, so use `show-instances` to inspect the retained selection. A blank attachment ID can represent a legacy attachment or status that is not yet reported.

For every DPU recorded for a Service VPC interface, verify current generic and slot-specific placement labels, current DPU network acknowledgement, and interface-specific DPF `ServiceChain` readiness for the current generation on the retained Node. Include those DPUs even when they are outside the host's current network selection. Missing labels, stale children, reprovisioning, or incomplete network acknowledgement can keep the status `Pending`.

With live HBN application enabled, network acknowledgement follows HBN application and successful DHCP handling. DHCP update success includes configuration persistence and reload, while a stop response acknowledges only queueing. Neither proves listener binding, leases, CNI completion, Pod health, continued HBN health, or traffic forwarding. Qualify those observations independently.

Record these additional canary observations before expanding admission:

* For IPv4, CNI configures the persisted MAC address, address, /31 route, and gateway before the container starts, using an image without a DHCP client. For IPv6, verify the /127 address and explicit next hop described above.
* Service VPC interfaces remain absent from tenant PF and VF inventory, and actual target traffic succeeds through normal target VFs.
* Tenant PFs and VFs retain Instance-over-VPC network security group (NSG) precedence. Hidden service SFs use only the selected VPC NSG, with no Instance fallback. Ports sharing a VPC and virtual routing and forwarding (VRF) instance retain their individual effective NSG indexes. Quarantine overrides both, and the VPC routing profile independently controls upstream default-route import.
* With overlap left at the default `false`, conflicts are rejected. Qualify an explicit `true` separately before offering it.
* An early CNI attempt, dependency failure, and daemon restart recover on retry without changing interface identity or reclaiming another interface's reservation.
* Same-VPC coexistence retains distinct SFs, MAC addresses, and links, with sufficient temporary capacity for both registrations.
* Detachment completes observed cleanup before prefixes, slots, and interface capacity are reused.

### Change a Service or VPC Selection

DPF Helm updates replace the complete stable-V1 definition and preserve the chart-provided `serviceID` unchanged in `DPUService.spec.serviceID`. It must remain case-insensitively unique among NICo-managed DPF Helm services that have not reached `Deleted`. Unchanged interface requirements permit otherwise supported revisions. Changing requirements requires zero active or terminating attachments and still follows the service's lifecycle rules.

For direct gRPC updates, `service_vpc_interfaces` is a presence-bearing wrapper containing the complete ordered requirements. A present empty wrapper removes the requirement. Omission is accepted only when the stored list is already empty. In a REST `PATCH` request, `serviceVpcInterfaces` is the complete list, an empty array removes the requirement, and omission or `null` resubmits the list that the REST API last recorded for the service. If the service has a requirement and was registered before the REST API supported `serviceVpcInterfaces`, omission returns HTTP `400` until Site inventory records the list. The CLI reads and resubmits the stored requirements when both `--service-vpc-family` and `--clear-service-vpc` are omitted. The two flags are mutually exclusive.

Attachment identity, service and version, and VPC selection do not change in place. Detach the service, wait for Service VPC interface cleanup, then add the service with the new selection. A newly created attachment receives a version 4 UUID. Re-adding the same service and version while service interfaces remain retained fails with `FAILED_PRECONDITION` (HTTP `412` through the REST API).

For staged workload migration, create a distinct extension-service registration. A same-VPC migration still needs temporary interface and SF capacity for both registrations.

### Stop Admission, Drain, and Roll Back

1. For complete Service VPC disablement, stop new admission by setting every configured deployment's family list to `[]` and restarting every Core replica. Pause registration creates and updates, and attachment changes other than detachment. For IPv6-only disablement, use the separate procedure below to preserve IPv4. Keep slot counts, interface reservations, NADs, and the CNI runtime in place. Disabling admission preserves accepted attachments, required parent repair, and cleanup.
1. Remove affected attachments through the full-list update, retaining unrelated services. Use `--detach-all` only when every extension service on that Instance should be removed:

   ```bash
   nico-admin-cli --cloud-unsafe-op admin instance update-extension-services \
     --instance 23072a44-0eb6-4867-9c2d-c65130b7134c --detach-all
   ```

1. Observe termination and Service VPC interface cleanup on every required DPU, and separately verify a successful CNI `DEL` for each departing consumer before runtime removal. Prefixes, slots, Service VPC interfaces, and deletion protection remain retained while cleanup is incomplete. An unreachable DPU remains retained until it recovers. Unchanged visible state alone does not prove cleanup.
1. Before shared-runtime removal or downgrade, delete all networked registrations through Core and wait for observed DPF cleanup and terminal `Deleted`. Normal public reads then omit the registration. A successful delete response only acknowledges the request. Family disablement alone does not prevent reconciliation from repairing existing registration resources.
1. Follow the chart's [Disablement and Downgrade](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#disablement-and-downgrade) procedure only after all consumers across deployments have drained. Explicitly disabling chart creation can delete the NAD and daemon. Deleting one service does not authorize removing shared resources.
1. Reduce capacity or restore the qualified earlier component set only after cleanup. For an earlier release without Astra Service VPC support, keep Astra's family list empty, complete Service VPC interface and DPF cleanup while the current Core release runs, roll back with the qualified provisioning configuration of the earlier release, and explicitly reprovision affected Astra DPUs.

A release without Astra Service VPC support rejects a nonempty Astra family list. v2.5.0 also advertises zero Astra slots, so a retained active routed Astra Service VPC interface can fail the DPU network configuration RPC (`GetManagedHostNetworkConfig`). Release v2.4.1 instead returns no slot inventory and an empty Service VPC interface list, so the retained interface does not fail the RPC but is omitted from the response. Clearing admission alone does not make either rollback safe.

Never delete allocation rows or reuse terminating prefixes and slots to force progress. Never run a Core release that discards service-network configuration while Service VPC interfaces remain. Retained references block VPC and service deletion. VPC deletion also refuses inactive or inconsistent VXLAN Network Identifier (VNI) allocations. Explicit inactive-VNI release is a separate action after consumers, peers, and fabric routes stop using the VNI. Attachment readiness does not establish that broader condition.

### Disable IPv6 While Preserving IPv4

Follow the [IPv6 rollback procedure](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#ipv6-rollback) for exact ordering. Keep registration writes and attachment changes other than detachment paused until the final consistent Core rollout and cleanup converge.

1. Remove only `ipv6` from `service_vpc_enabled_address_families` on the deployments being disabled and restart every Core replica. Detach affected IPv6 services by submitting the complete retained service list, including IPv4 services. Keep the shared IPv6 NAD, registrations, and executable while another deployment still uses them.
1. Before site-wide IPv6 runtime removal, clear IPv6 admission on every supported deployment and replica. Record departing Pod UIDs, DPU nodes, and CNI container IDs, and observe the matching successful OVS `DEL` calls through authorized runtime diagnostics. Attachment cleanup and Pod disappearance alone do not establish CNI teardown. Retain the NAD and executable if this evidence is unavailable.
1. After all active and terminating IPv6 consumers finish network and CNI cleanup, delete every IPv6 registration through Core, including dormant registrations, and wait for terminal cleanup and public absence. Otherwise, reconciliation can repair references after family disablement.
1. Set only the top-level `serviceVpcNetworks.ipv6.enabled` value to `false`, retain explicit IPv4 enablement and sibling settings, restart every replica, and verify Argo CD convergence and IPv6 NAD absence. Remove or downgrade the executable only after no consumer or repairing registration can reference it.
1. Before rolling back to a Core release whose packaged chart lacks IPv6 support, remove the complete `serviceVpcNetworks.ipv6` block from top-level and deployment-local DHCP `extra_helm_values`. Publish and verify these values using the current Core release before downgrading. An `ipv6.enabled=false` block still fails the earlier chart's schema. Keep IPv4 explicitly `true` if retained, or explicitly `false` if unused, so Core publishes the change instead of leaving the stable release unmanaged.

Capture and verify the intended IPv4 NAD, daemon and service-pod identities, restart counts, and connectivity through each rollback step. Retain the stable release on a chart that supports `serviceDaemonSet.enabled`. An older chart can ignore suppression and deploy an additional NICo DHCP server.

## Typical Workflow

1. Create a DPU Extension Service with a Pod manifest (and optional registry credentials).
1. Deploy the service by referencing it in instance config's extension service config when creating or updating an Instance.
1. Monitor deployment status on the Instance until every required DPU reports `Running`.
1. Upgrade by creating a new service version, then updating each affected Instance to reference the new version.
1. When deleting an instance, DPU extension services will be automatically removed from attached DPUs.

> **Important:** Creating or updating a service definition does not automatically redeploy running Instances. To roll out a new version, update the Instance's `dpuExtensionServiceDeployments`.

## Core Concepts

| Concept | Description |
|---|---|
| **DPU Extension Service** | A reusable tenant-owned service definition with a type, name, description, and one or more versions. |
| **Version** | An immutable snapshot of the Pod manifest (`data`), optional registry credentials, and optional observability configuration. Versions use NICo config version strings (for example, `V1-T1761856992374052`). |
| **Deployment** | An association between an Instance and a specific `(service_id, version)` pair. |
| **Active versions** | All non-deleted versions available for deployment. Older versions remain until explicitly deleted. |
| **Terminating services** | When a service is removed from an Instance, NICo tracks it until the affected DPUs confirm termination. |

**Important Constraints:**

* Service names must be case-insensitive unique among non-deleted services within a tenant. After a service is deleted, a new service in the same tenant may reuse the same name.
* Service type and tenant ownership are immutable after creation.
* An Instance may deploy multiple services but at most one version of each service at a time.
* Instance extension service changes are only accepted while the Instance is in `Ready` state.

## Managing DPU Extension Services

### Create an DPU Extension Service

Create a service definition before deploying it to an Instance.

To create a service definition of type `KubernetesPod`, prepare a Pod manifest according to [Kubernetes Pod requirements](#kubernetes-pod-requirements)

**REST API:** `POST /v2/org/{org}/nico/dpu-extension-service`

```json
{
  "name": "my-sidecar",
  "description": "Sidecar workload",
  "serviceType": "KubernetesPod",
  "siteId": "60189e9c-7d12-438c-b9ca-6998d9c364b1",
  "data": "apiVersion: v1\nkind: Pod\nmetadata:\n  name: my-sidecar\nspec:\n  containers:\n    - name: app\n      image: busybox:latest\n      command: [\"sh\", \"-c\", \"sleep 3600\"]"
}
```

**Admin CLI:**

```bash
nico-admin-cli extension-service create \
  --id '<service-id>' \
  --name test1 \
  --type kubernetes-pod \
  --tenant-organization-id '<org-id>' \
  --data "$(< test_pod.txt)"
```

To include private registry credentials, add a `credentials` object to the request body. See [Registry credentials](#registry-credentials). All three credential flags (`--registry-url`, `--username`, `--password`) are required tenant wants to supply a credential.

```bash
# With private registry credentials
nico-admin-cli extension-service create \
  --id '<service-id>' \
  --name test1 \
  --type kubernetes-pod \
  --tenant-organization-id '<org-id>' \
  --data "$(< test_pod.txt)" \
  --username '$oauthtoken' \
  --password '<registry-token>' \
  --registry-url 'nvcr.io/<org-name>'
```

### List DPU Extension Services

**REST API:** `GET /v2/org/{org}/nico/dpu-extension-service`

Optional query parameters: `siteId`, `status`, `query`, `includeRelation`, `pageNumber`, `pageSize`, and `orderBy` (`NAME_ASC`, `NAME_DESC`, `STATUS_ASC`, `STATUS_DESC`, `CREATED_ASC`, `CREATED_DESC`, `UPDATED_ASC`, `UPDATED_DESC`).

**Admin CLI:**

```bash
nico-admin-cli extension-service show
```

Optional filters: `--type`, `--name`, `--tenant-organization-id`.

### Get an extension service

Retrieve a single service, including its latest version and list of active versions.

**REST API:** `GET /v2/org/{org}/nico/dpu-extension-service/{dpuExtensionServiceId}`

**Admin CLI:**

```bash
nico-admin-cli extension-service show --id '<service-id>'
```

### Get a DPU Extension Service Version

Retrieve the Pod manifest and metadata for a specific version.

**REST API:** `GET /v2/org/{org}/nico/dpu-extension-service/{dpuExtensionServiceId}/version/{version}`

**Admin CLI:**

```bash
nico-admin-cli extension-service get-version --service-id '<service-id>' --versions '<version>'
```

### Update a DPU Extension Service

Changes to `data`, `credentials`, or `observability` create a **new** immutable version which the latest version number of the extension service is incremented. Changes to name or description only do not create a new version, latest version number stays unchanged. Identical specs are rejected.

**REST API:** `PATCH /v2/org/{org}/nico/dpu-extension-service/{dpuExtensionServiceId}`

```json
{
  "data": "apiVersion: v1\nkind: Pod\nmetadata:\n  name: my-sidecar-v2\nspec:\n  containers:\n    - name: app\n      image: busybox:1.36\n      command: [\"sh\", \"-c\", \"sleep 3600\"]"
}
```

Optional fields: `name`, `description`, `credentials`, and `observability`. Omit `data` to update metadata only.

**Admin CLI:**

```bash
nico-admin-cli extension-service update \
  --id '<service-id>' \
  --data "$(cat pod-v2.yaml)" \
  --if-version-ctr-match 2
```

Use `--if-version-ctr-match` (CLI only) to prevent concurrent update conflicts.

### Delete a DPU Extension Service or Version

Deletion succeeds only when no Instance is using the version being deleted. If a version is still deployed, remove it from affected Instances first. When all versions are deleted, the service itself is removed automatically. Deleted service names are released and can be reused by new services in the same tenant.

**REST API:**

* Delete all versions: `DELETE /v2/org/{org}/nico/dpu-extension-service/{dpuExtensionServiceId}`
* Delete a specific version: `DELETE /v2/org/{org}/nico/dpu-extension-service/{dpuExtensionServiceId}/version/{version}`

**Admin CLI:**

```bash
# Delete the entire service (all versions)
nico-admin-cli extension-service delete --id '<service-id>'

# Delete specific versions
nico-admin-cli extension-service delete --id '<service-id>' --versions '<version1>,<version2>,...'
```

---

## Managing Instance DPU Extension Service Deployments

Manage deployments through the REST API or the [`instance update-extension-services`](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/instance/instance-update-extension-services.md) admin CLI command.

### Deploy DPU Extension Services to an Instance

Reference a service and its exact version string, such as `V1-T1761856992374052`, when creating or updating an Instance. The REST API and the admin CLI both require the version.

**REST API:**

* Create Instance: `POST /v2/org/{org}/nico/instance`
* Batch create: `POST /v2/org/{org}/nico/instance/batch`
* Update Instance: `PATCH /v2/org/{org}/nico/instance/{instanceId}`

Include `dpuExtensionServiceDeployments` in the request body. For PATCH, a
supplied array replaces the complete desired list. Include every deployment
you want to retain: omitting a service from that array requests its
termination. Omitting the field preserves the existing list; an empty array
removes all deployments.

```json
{
  "dpuExtensionServiceDeployments": [
    {
      "dpuExtensionServiceId": "497f6eca-6276-4993-bfeb-53cbbbba6f08",
      "version": "V1-T1761856992374052"
    }
  ]
}
```

The following REST attachment example requires a build with [Service VPC attachment support](https://github.com/dsx-ai-factory/infra-controller/pull/10156). NICo v2.5.0 does not support this field.

For a service with a Service VPC interface, add `serviceVpcIds` with one VPC ID. When you create an attachment or reattach a `Terminating` deployment, the VPC must be an FNN VPC in the `Ready` state at the Instance's Site. A VPC owned by another Tenant also requires the Instance Tenant's effective `crossTenantInterfaceCreation` capability at that Site. A reattachment applies these checks to the stored selection when `serviceVpcIds` is omitted, `null`, or empty. A deployment that is not `Terminating` keeps its selection without these checks, even after the VPC leaves the `Ready` state or the Tenant loses the capability. On an existing attachment, omission, `null`, or an empty array preserves the stored selection, and a different selection returns HTTP `400`. To change the VPC, remove the deployment, wait until it disappears from the Instance `GET` response, and then add it with the new selection. A reattachment that is blocked because cleanup of the previous Service VPC interfaces is incomplete returns HTTP `412`. Service VPCs do not add tenant OS interfaces and do not belong in `vpcId` or `secondaryVpcIds`. The following example attaches a service with a Service VPC interface:

```json
{
  "dpuExtensionServiceDeployments": [
    {
      "dpuExtensionServiceId": "497f6eca-6276-4993-bfeb-53cbbbba6f08",
      "version": "V1-T1761856992374052",
      "serviceVpcIds": ["3fa85f64-5717-4562-b3fc-2c963f66afa6"]
    }
  ]
}
```

During normal Instance provisioning, the host state machine does not wait for extension services. With NICo-managed networking, after the host reaches the internal `Ready` state, the tenant-visible Instance state remains `Configuring` until all configured extension services reach a running state on every required DPU. While phone-home is pending, the tenant-visible state remains `Provisioning`. `KubernetesPod` services use the Instance network configuration's DPU selection, including its fallback rules. For attachments with Service VPC interfaces, the [DPUs stored with those interfaces](#dpf-helm-attachment-status) can block readiness even outside the current host-network selection. Readiness also requires synchronized extension-service configuration and `Terminated` status for every retained terminating attachment, even when no active services remain configured.

### Upgrade a Deployed DPU Extension Service for an Instance

1. Update the service definition to create a new version (see [Update a DPU Extension Service](#update-a-dpu-extension-service)).
1. Update each affected Instance to reference the new version in `dpuExtensionServiceDeployments`, including every other deployment you want to retain.

The Instance remains in `Ready` state while DPUs asynchronously apply the new configuration. Monitor progress through the Instance deployment status.

### Remove DPU Extension Services from an Instance

Update the Instance and remove the entry from `dpuExtensionServiceDeployments`. NICo terminates the service on each DPU and reports `Terminating`, then `Terminated`, in the Instance status that Core and the admin CLI report. Through the REST API, the deployment reports `Terminating`, or `Error` if teardown encounters an error, until it disappears from the Instance `GET` response.

During Instance deallocation, NICo waits for all extension services to reach `Terminated` on every DPU before completing cleanup.

### Check Instance DPU Extension Service Deployment Status

**REST API:** `GET /v2/org/{org}/nico/instance/{instanceId}`

The response includes `dpuExtensionServiceDeployments` with per-service deployment status. The REST API reports `Pending`, `Running`, `Error`, `Failed`, or `Terminating`. It reports a Core `Terminated` status as `Terminating`, and it keeps the deployment's previous status while Core reports `Unknown`. A removed deployment reports `Terminating`, or `Error` if teardown encounters an error, until it disappears from `dpuExtensionServiceDeployments`, so poll for its absence instead of `Terminated`. [Deployment Status Values](#deployment-status-values) defines the statuses that Core reports. Each deployment also reports `serviceVpcIds`, which remains populated while the deployment is `Terminating`.

### Find Instances using an extension service

**Admin CLI:**

```bash
nico-admin-cli extension-service show-instances --service-id '<service-id>'
```

Optionally filter by version: `--version '<version>'`.

---

## Reference

### Kubernetes Pod Requirements

For DPU Extension Service defined with `KubernetesPod` type, the `data` field of the DPU Extension Service must be a valid Kubernetes **Pod** manifest in YAML format.

The pod manifest must not exceed 64 KB and the pod manifest must have following fields:

* `apiVersion`
* `kind: Pod`
* `metadata.name`
* `spec.containers` — a non-empty array

**Example:**

```yaml
apiVersion: v1
kind: Pod
metadata:
  name: busybox-sidecar
spec:
  containers:
    - name: busybox-container
      image: busybox:latest
      command: ["sh", "-c", "echo 'BusyBox container running' && sleep 3600"]
```

### Registry Credentials

For DPU Extension Service defined with `KubernetesPod` type, in order for the DPU agent to pull images referenced in the pod manifest, tenant should provider credentials when creating or updating a service:

```rpc
message DpuExtensionServiceCredential {
  string registry_url = 1;
  oneof type {
    UsernamePassword username_password = 2;
  }
}
```

Credentials are kept in the NICo credential store and will not be displayed when tenant queries service definition through REST API or admin CLI. Each field must be non-empty and at most 255 characters. Deleting a service version removes its associated credentials from the store.

The registry URL is used as an image match prefix for kubelet's [image credential provider](https://kubernetes.io/docs/tasks/administer-cluster/kubelet-credential-provider/). NICo matches credentials against the image reference by prefix.

**Examples:**

* Images `nvcr.io/nvforge/abcd` and `nvcr.io/nvforge/efgh` → use `registryUrl` of `nvcr.io/nvforge` (no trailing `/`).
* Image `nvcr.io/nv-ngn/sdn/controller:latest` → use `registryUrl` of `nvcr.io/nv-ngn/sdn`.

**Multiple services with different credentials:** Each service that needs its own credentials must use a distinct `registryUrl` prefix. If two services share the same prefix (for example, both use `nvcr.io/nvforge`) with different username/password pairs, kubelet may apply either credential non-deterministically.

DPUs pull images through a site-controller SOCKS5 proxy (`socks5://socks.forge:1888`). No additional proxy configuration is required in the service definition.

### Versioning

| Action | Creates new version? |
|---|---|
| Create service | Yes — initial version `V1`, `version_ctr` set to 1 |
| Update name or description only | No |
| Update `data`, `credentials`, or `observability` | Yes — increments `version_ctr` |
| Submit identical `data` and credentials | Rejected |

Previous versions remain available for deployment until deleted. To roll out a new version, update each Instance's `dpuExtensionServiceDeployments`.

### Deployment Status Values

The following values describe `KubernetesPod` deployment status:

| Status | Meaning |
|---|---|
| `Pending` | Deployment is in progress. |
| `Running` | At least one container is reported, every reported container is running or has exited successfully, and no container startup timeout is reported. |
| `Terminating` | The service is being removed from the Instance. The agent reports `Terminating` while any container is running or created and no container is `UNKNOWN`, or while an empty Pod sandbox is not ready. |
| `Terminated` | During removal, the agent reports `Terminated` when no Pod sandbox remains, when the remaining sandbox has no containers and does not report a not-ready state, or when every reported container has exited. |
| `Failed` / `Error` | Deployment or teardown encountered an error. Check the status message on the Instance. |
| `Unknown` | Status is not yet available, DPUs have not synced the desired configuration, or a DPU reports `Unknown` because a container is `UNKNOWN`. |

For an active service, a declared container that remains missing, `CREATED`, or `UNKNOWN` for the 10-minute container startup timeout causes `Error`.

NICo aggregates Kubernetes Pod status across the DPUs selected by the Instance network configuration, including its fallback rules. Any `Error` or `Failed` report makes the overall status `Error`. Otherwise, `Unknown` takes precedence over `Pending`. Every required DPU must report `Running` for the overall status to be `Running`.

### Instance Lifecycle Behavior

**Provisioning:** [Normal provisioning](../architecture/state_machines/managedhost.md#network-readiness-gates) proceeds from `WaitingForNetworkConfig` directly to `WaitingForRebootToReady`, then requests a host reboot and enters the internal `Ready` state. With NICo-managed networking, extension services must also be ready for the tenant-visible state to become `Ready`. Operator-managed networking bypasses that requirement. `WaitingForExtensionServicesConfig` handles instances that persisted this state or `WaitingForStorageConfig` on an older release.

**Configuration updates:** Extension services can be added, upgraded, or removed while the Instance is in `Ready` state. Removed services are tracked as terminating until every required DPU confirms `Terminated`.

**Deallocation:** During teardown, NICo waits in `WaitingForNetworkReconfig` until all extension services report `Terminated` before completing cleanup.

## DPF Helm Attachment Status

Demand-driven `DpfHelmChart` attachments without Service VPC interfaces report `Running` when NICo observes the expected placement label on the required `DPUDevice` resources.

For attachments with Service VPC interfaces, status uses the DPU IDs stored with those interfaces, including DPUs outside the current host-network selection. The attachment reports `Running` when every Service VPC interface has the expected generic and slot-specific placement labels on its `DPUDevice`, a current DPU network acknowledgement, and a `ServiceChain` on the retained Node with `ServiceChainReconciled=True` and `Ready=True` for the current generation. Verify application and Pod health separately.

Chain evidence must identify the expected `DPUServiceChain` registration and `ServiceChainSet`, with the `ServiceChain` controlled by that set and placed on the retained Node, whose Kubernetes UID is unchanged. Evidence must match the current attachment and chain-selector configuration. A started DPU reprovision request, an active persisted DPU reprovision state, or recorded finalizer bypass prevents `Running`.

With live HBN application enabled, the service-network acknowledgement identifies the fetched Instance network generation and complete applied Service VPC interface UUID set. The agent publishes it only after HBN has successfully applied matching configuration and DHCP handling for that response succeeds. DHCP `UpdateAndReloadConfig` waits for the control loop's configuration persistence and reload result. When no listeners should remain, successful `StopServer` submission acknowledges request queueing. The local-development setting `skip-reload = true` in `[hbn]` with the default `--hbn-config-mode=container-exec` only saves HBN configuration. Successful DHCP handling can still produce an acknowledgement without HBN application.

The acknowledgement does not prove DHCP listener readiness or lease delivery, service networking through CNI, Pod health, HBN health after application, or traffic forwarding.

Normal removal retains the attachment and its service-network allocations until placement withdrawal, required network acknowledgement, and DPF chain isolation are confirmed. Supported cleanup requires the retained Node to remain present with the same Kubernetes UID and assumes normal processing of DPF cleanup finalizers with no other forwarding path. The [Default Service VPC Cleanup](../playbooks/force_delete.md#default-service-vpc-cleanup) contract describes the required evidence and force-delete override. [Network Cleanup](../operations/tenant-lifecycle-cleanup.md#network-cleanup-between-tenants) describes normal Instance release.
