# Troubleshooting Service VPCs

Use this playbook for Service VPC enablement and attachment failures on an FNN site whose DPUs are managed by the DOCA Platform Framework (DPF). Compare the site configuration with the [minimal configuration example](../manuals/dpu_extension_service.md#minimal-ipv4-and-ipv6-configuration-for-bf3-and-generic-bf4). Then collect the affected service's registration, Instance status, and attachment records with the [`extension-service show`](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/extension-service/extension-service-show.md), [`instance show`](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/instance/instance-show.md), and [`extension-service show-instances`](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/extension-service/extension-service-show-instances.md) commands.

Run `nico-admin-cli -f json instance show <instance-id>` to identify the DPUs to inspect. For each attachment with a Service VPC interface, the `dpu_statuses` entries list every DPU recorded for its interfaces, including DPUs outside the host's current network selection. Each entry reports a status message while Core waits for evidence from that DPU.

On the management cluster, inspect the `DPUDevice`, `DPUService`, and `DPUServiceCredentialRequest` resources. On the DPU cluster, inspect the Node, `ServiceChainSet`, `ServiceChain`, Pod, and `NetworkAttachmentDefinition` (NAD) resources. The default DPF namespace is `dpf-operator-system`.

## Core Fails Startup or New Slots Do Not Appear

Read the first DPF or configuration error that Core reports at startup. Positive slot counts require `tenant_prefix_overlap_enabled = false` and an unset `site_global_vpc_vni`. Check scalable function (SF) and Host-Based Networking (HBN) interface capacity for every configured deployment against the capacity rules in the [Core configuration reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#dpuconfig).

If startup succeeds, verify the `br-svc-<index>` bridge, the HBN `iface_svc_<index>` interface, and the `d_iface_svc_<index>` Dynamic Host Configuration Protocol (DHCP) listener on each affected DPU. Slot changes require DPU reprovisioning and HBN and DHCP redeployment.

## Registration Stays in Creating or Updating

Read the `Lifecycle Reason` field in the `extension-service show` output. If the reason reports a disabled family, compare `service_vpc_enabled_address_families` across Core replicas and check that a supported deployment enables the family. For a DPF retry reason, search the Core logs for the service ID to find the underlying DPF error. Then inspect any DPF resources on the management cluster labeled `nico/extension-service-id=<service-id>`. The [Service VPC and additional SF capacity](../manuals/dpf.md#service-vpc-and-additional-sf-capacity) reference describes family admission and registration states.

## Attachment Request Is Rejected

For a new attachment, check that the registration is `Ready`, that the request supplies one VPC ID, and that every target DPU's deployment enables the family. An existing active attachment does not require a `Ready` registration or an enabled family. The participating host VPCs and the selected VPC must be live FNN VPCs. Check the overlap policy, eligible `/31` or `/127` capacity, and the Service VPC interface and slot limits. Terminating attachments still occupy capacity. Through the REST API, the selected VPC must also be `Ready` at the Instance's Site, and a VPC owned by another tenant requires the `crossTenantInterfaceCreation` capability. [Deploy DPU Extension Services to an Instance](../manuals/dpu_extension_service.md#deploy-dpu-extension-services-to-an-instance) describes the attachment requirements.

## Pod Reports a Missing NAD or IPv4 Disappears after IPv6 Enablement

Inspect the shared `nico-service-vpc` `DPUService` and check that its Argo CD Applications are Synced and Healthy. Check the family's NAD (`nico-service-vpc-ipv4` or `nico-service-vpc-ipv6`) in the release namespace on the DPU cluster.

Set both family controls in the top-level DHCP service's `extra_helm_values.serviceVpcNetworks`, because deployment-local values cannot enable them. While either control is explicit, an omitted family defaults to `false`, so keep IPv4 explicitly enabled when you enable IPv6 on a site that uses both families. Core reconciles the platform release only at startup, so after correcting the values, restart every Core replica consistently. Then verify Argo CD convergence and the NAD on the affected DPU cluster. The DHCP chart's [Stable Platform Ownership](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#stable-platform-ownership) section describes the platform release and its values.

## Service Pod Does Not Schedule or Its ServiceChain Stays Unready

Compare the generic and slot-specific placement labels on the `DPUDevice` and the DPU cluster Node. Check Pod events and verify that the chart renders the `nvidia.com/bf_sf` request and limit on the consuming container. If several Pods match, inspect surge and termination ordering. DPF `ServiceChain` selection requires exactly one Pod matching the Node, namespace, and labels, counting Pending, Failed, and deleting Pods. The DHCP chart's [IPv6 Service-VPC Network](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#ipv6-service-vpc-network) section describes this requirement and rollout ordering for both families.

## Core Cannot Observe a Ready ServiceChain

An attachment stays `Pending` although an administrator can see a ready `ServiceChain`. Check that the Core Helm value `dpf.serviceVpcObserverClusters` (`nico-api.dpf.serviceVpcObserverClusters` in the umbrella chart) lists the affected `DPUCluster`. That cluster's `DPUServiceCredentialRequest` must report a `status.targetClusterUID` that matches the current `DPUCluster` unique identifier (UID) and a future `status.expirationTimestamp`. The request's `ServiceAccountReconciled` and `SecretReconciled` conditions must be `True` for its current generation. Verify that Core can read the request and its Secret, and that the issued observer can list Node, `ServiceChainSet`, and `ServiceChain` resources. Run these checks with Core's identity and the issued observer identity, because an administrator identity does not prove their access. The [observer credential checks](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#ipv6-service-vpc-network) describe the required evidence.

## Attachment Stays Pending with Placement and a Ready ServiceChain

The following per-DPU status message means that the DPU's network acknowledgement is not current:

```text
Waiting for applied HBN configuration and successful DHCP submission for the current network generation.
```

Core first requires the DPU to acknowledge the current managed-host network configuration version. It then requires the DPU's Service VPC report to match the current Instance network generation and the complete set of active Service VPC interfaces on that DPU. Compare the desired and reported managed-host versions as described in [Inspect the Wait Condition](stuck_objects/waiting_for_network_config.md#inspect-the-wait-condition). The `dpu network status` output does not include the Service VPC report.

Inspect the DPU agent, HBN, NVUE, and NICo DHCP server logs on that DPU and resolve HBN apply failures, stale responses, or DHCP control failures. [Inspect DPU Logs](stuck_objects/waiting_for_network_config.md#inspect-dpu-logs) describes where to find the agent and HBN logs. Positive slot counts require the agent's DHCP gRPC control (`--dhcp-grpc-server`), even before an attachment exists and when every Service VPC interface uses IPv6. An agent without DHCP gRPC control rejects populated slot inventory and does not acknowledge the network configuration. [DPF Helm Attachment Status](../manuals/dpu_extension_service.md#dpf-helm-attachment-status) describes the network acknowledgement.

## Pod Sandbox Fails or svc0 Has No Address

For IPv4, check the host DHCP Container Network Interface (CNI) binary, the `/run/vpc/cni/dhcp.sock` socket, the DPU's IPv4 loopback, and a bound `d_iface_svc_<index>` listener. Compare the Pod's media access control (MAC) address and the slot that receives its DHCP request with the reservation. For IPv6, run `CNI_COMMAND=VERSION <cni-bin-dir>/nico-service-vpc-ipam` and the host reservation probe to distinguish an absent reservation from an unavailable agent socket. Substitute the agent chart's `serviceVpcIpam.cniBinDir` value for `<cni-bin-dir>` (default `/opt/cni/bin`). Verify that the allocated SF uses the Open vSwitch (OVS) kernel netdevice path and invokes IP address management (IPAM). The DHCP chart README describes the [IPv4 runtime](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#ipv4-service-vpc-network), the [IPv6 runtime](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#ipv6-service-vpc-network), and the [host reservation probe](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#host-reservation-probe).

## Attachment Is Running but Target Traffic Fails

From the Pod network namespace, inspect the route to the target and check that it selects `svc0` and the HBN gateway. Inspect competing default routes and Multus `default-route` selections. Then check neighbor reachability, the selected VPC's routes and network security group (NSG), quarantine, and the VPC and return path of the target's virtual function (VF). `Running` does not prove Pod health or target traffic, so verify both independently. [Canary Verification](../manuals/dpu_extension_service.md#canary-verification) lists the checks to repeat.

## Detach or Instance Release Stays in Cleanup

Use the `extension-service show-instances` output to inspect the retained VPC selection and the `Removing` configuration status. Core reclaims the attachment only after it observes the following evidence for every recorded DPU:

- The placement labels are withdrawn from the `DPUDevice`.
- The current `ServiceChainSet` generation acknowledges the exclusion.
- A complete listing of the namespace, taken after that acknowledgement, contains no relevant `ServiceChain`, including chains whose `spec.node` is empty or omitted.
- The required DPU network acknowledgement is current.

Recover an unavailable DPU, or investigate a changed Node UID or a stuck finalizer. Keep allocations reserved until you observe cleanup. Retire a shared NAD only through the site-wide [Disablement and Downgrade](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#disablement-and-downgrade) or [IPv6 Rollback](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#ipv6-rollback) procedure, after every consumer of that family has drained and you observe each matching OVS `DEL`. [Default Service VPC Cleanup](force_delete.md#default-service-vpc-cleanup) describes the cleanup evidence and the force-delete override.
