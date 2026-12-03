# Example API Workflows

This section provides example REST API workflows for common NICo tasks. All examples use `curl` for API calls and assume a bearer token authentication system is in place.

## Viewing Site Inventory

<AccordionGroup>
  <Accordion title="View Your Sites">
    Use the value of `id` from the output of the preceding example as the value for the infrastructureProviderId URL parameter:
    <Code src="snippets/input/view_sites.sh" title="Example Call" />
    The Site ID in the response is a required input for many configuration requests.
    <Code src="snippets/output/view_sites.json" title="Example Response" />
  </Accordion>
  <Accordion title="View Your Machines">
    Use the `id` value from the output of the preceding examples as the values for the `infrastructureProviderId` and `siteId` URL parameters. The following sample command uses URL parameters to filter for machines that are in a `Ready` state and are not assigned an instance type.
    <Code src="snippets/input/view_machines.sh" title="Example Call" />
    <Code src="snippets/output/view_machines.json" title="Example Response" />
  </Accordion>
  <Accordion title="View Existing IP Blocks">
    Use the value of `id` from the output of the preceding example as the value for the `infrastructureProviderId` and `siteId` URL parameters.
    The response includes automatically created Site fabric IP Blocks. New blocks normally use the CIDR as their name. Reused blocks retain their name and description, including the `site-fabric-ipv4-192-168-20-0-24` name shown in this example response.
    <Code src="snippets/input/view_ip_blocks.sh" title="Example Call" />
    <Code src="snippets/output/view_ip_blocks.json" title="Example Response" />
  </Accordion>
</AccordionGroup>

## Managing Virtual Private Clouds

<Note>
`networkVirtualizationType` selects the VPC's tenant network resource. `FNN`
VPCs use VPC Prefixes, and their Instance interfaces reference a
`vpcPrefixId`. `ETHERNET_VIRTUALIZER` VPCs use IPv4 Subnets, and their Instance
interfaces reference a `subnetId`. `FLAT` VPCs attach the network automatically
and use neither resource. `FNN` is the supported target for production
deployments with DPUs.

`tenantId` is the ID of the Tenant organization generated during setup. This value is distinct from the organization name used in the API URL path.
</Note>

<AccordionGroup>
  <Accordion title="Create a VPC">
    Create an `FNN` VPC and specify a name.
    <Code src="snippets/input/create_vpc.sh" title="Example Call" />
    <Code src="snippets/output/create_vpc.json" title="Example Response" />
  </Accordion>
  <Accordion title="(Optional) Confirm the VPC Status">
    Poll the VPC endpoint to confirm the status changes to `Ready`:
    <Code src="snippets/input/poll_vpc_status.sh" title="Example Call" />
    <Code src="snippets/output/poll_vpc_status.json" title="Example Response" />
  </Accordion>
  <Accordion title="Add an Instance with a Single Interface">
    Add one or more compute instances. The `interfaces` array configures how each DPU port is assigned a network address. This example requires the pre-existing `ETHERNET_VIRTUALIZER` VPC and IPv4 Subnet from the Subnet examples below, so the interface specifies a `subnetId`. The VPC ID is distinct from the `FNN` VPC created above.

    The `isPhysical` flag determines whether a physical function (PF) or a virtual function (VF) is configured on the DPU port. Set `isPhysical: true` for standard bare-metal configurations. VFs (`isPhysical: false`) are used when running VMs on the host that require direct hardware passthrough of a DPU port.
    <Code src="snippets/input/create_instance_single_interface.sh" title="Example Call" />
    <Code src="snippets/output/create_instance_single_interface.json" title="Example Response" />
  </Accordion>
  <Accordion title="Add an Instance with Multiple Interfaces">
    <Code src="snippets/input/create_instance_multiple_interfaces.sh" title="Example Call" />
    <Code src="snippets/output/create_instance_multiple_interfaces.json" title="Example Response" />
  </Accordion>
  <Accordion title="(Optional) Confirm the Instance Status">
    Poll the Instance to confirm the status changes to `Ready`:
    <Code src="snippets/input/poll_instance_status.sh" title="Example Call" />
    <Code src="snippets/output/poll_instance_status.json" title="Example Response" />
  </Accordion>
</AccordionGroup>

## Allocating Machines

Before allocating Machines, you should have the ID of the Instance Type. You can get the ID by making a `GET` request to the `/v2/org/{org-name}/nico/instance/type` endpoint and specifying the `infrastructureProviderId=<provider-id>` and `siteId=<site-id>` parameters.

<AccordionGroup>
  <Accordion title="Allocate Compute Instances">
    <Code src="snippets/input/allocate_machines.sh" title="Example Call" />
    <Code src="snippets/output/allocate_machines.json" title="Example Response" />
  </Accordion>
</AccordionGroup>

## Assigning Instance Types to Machines

Before assigning Instance Types, you should have the ID of the Instance Type. You can get the ID by making a `GET` request to the `/v2/org/{org-name}/nico/instance/type` endpoint and specifying the `siteId=<site-id>` parameter.

<AccordionGroup>
  <Accordion title="Get Machines Without an Instance Type">
    Get the machines that do not have an instance type assigned and that report a status of `Ready`:
    <Code src="snippets/input/get_machines_without_instance_type.sh" title="Example Call" />
    <Code src="snippets/output/get_machines_without_instance_type.json" title="Example Response" />
  </Accordion>
  <Accordion title="Associate Machines with an Instance Type">
    You can specify one or more machine IDs in the `machineIds` parameter.
    <Code src="snippets/input/associate_machines_with_instance_type.sh" title="Example Call" />
    <Code src="snippets/output/associate_machines_with_instance_type.json" title="Example Response" />
  </Accordion>
</AccordionGroup>

## Managing Operating Systems

Before adding an operating system image, ensure you have:

- An iPXE script as a one-line string.
- **Optional**: A cloud-init script as a one-line string.
- For the iPXE string and cloud-init string, replace newline characters with `\n` and escape quotation marks with `\"`.
- Your Tenant ID.

<AccordionGroup>
  <Accordion title="Add an Operating System Image">
    <Code src="snippets/input/add_operating_system.sh" title="Example Call" />
    <Code src="snippets/output/add_operating_system.json" title="Example Response" />
  </Accordion>
  <Accordion title="Add an Image-Based Operating System">
    The `imageDisk` value identifies the whole disk that NICo overwrites. A `/dev/disk/by-id/` selector is stable across enumeration changes but must exist on every eligible machine. Use `smallest` only when the intended boot disk is consistently the smallest whole disk. See [Image-Based Operating Systems](../../docs/configuration/image-based-operating-systems.md) for selection, update, and filesystem-identity behavior.
    <Code src="snippets/input/add_image_operating_system.sh" title="Example Call" />
    <Code src="snippets/output/add_image_operating_system.json" title="Example Response" />
  </Accordion>
</AccordionGroup>

## Managing Subnets and VPC Prefixes

Before managing these resources, ensure you have a tenant IP Block at the VPC's
Site. An IPv4 Subnet requires that block to be `Ready`. VPC Prefixes configure
`FNN` VPCs. IPv4 Subnets configure `ETHERNET_VIRTUALIZER` VPCs.

<AccordionGroup>
  <Accordion title="Add a Subnet">
    Add an IPv4 Subnet to a Ready `ETHERNET_VIRTUALIZER` VPC. Before running this example, use the [Create VPC endpoint](/infra-controller/rest-api-reference/api-reference/vpc/create-vpc) to create that VPC and set `networkVirtualizationType` to `ETHERNET_VIRTUALIZER`. Replace the pre-existing sample VPC ID `f466a2d5-5820-4824-a845-3218fdff801b` with the new VPC's ID. This VPC is distinct from the `FNN` VPC used by the VPC Prefix examples. The Subnet's `ipv4BlockId` identifies a Ready IPv4 IP Block granted to the Tenant through an Allocation (`managed: true`) at the same Site, and `prefixLength` accepts values from 8 through 30.
    <Code src="snippets/input/create_subnet.sh" title="Example Call" />
    <Code src="snippets/output/create_subnet.json" title="Example Response" />
  </Accordion>
  <Accordion title="Confirm the Subnet Is Ready">
    A successful create returns `201`, keeps the reserved prefix, and can report `Pending`. Poll this same subnet ID for `Ready` before using it for an Instance. If it becomes `Error`, or you reach your wait limit, inspect `statusHistory`. A `Pending` result or elapsed wait does not release the claim.
    <Code src="snippets/input/poll_subnet_status.sh" title="Example Call" />
    <Code src="snippets/output/poll_subnet_status.json" title="Example Response Body" />

    To abandon the request, follow [Delete Subnet](/infra-controller/rest-api-reference/api-reference/subnet/delete-subnet) using the original ID. Retry an unconfirmed DELETE, including `503`, with that same ID. After DELETE returns `202`, poll GET for `404` before creating a replacement. If it remains `Deleting` at your local wait limit, check for attached REST interfaces and [remove them before expecting prefix release](/infra-controller/documentation/operations-day-2/upgrading-nico#upgrades-that-introduce-ipv4-subnet-claim-retention). Ask the operator to verify settlement if deletion still does not finish.

    If Site refuses a DELETE, correct the reported cause before retrying with the same ID. When two DELETEs overlap or an earlier request lost its reply, REST may still be waiting to confirm removal. In that case the subnet stays `Deleting`, its prefix stays reserved, new interfaces must wait, and a name or description PATCH returns `409`.

    If creation returns an error with `data.id`, GET that ID and check the VPC ID, IPv4 block ID, and prefix length against the original request. The name and description can change after creation. A duplicate-name `409` identifies an existing subnet that can belong to a different VPC or IP block. Inspect it without deleting it to undo the failed POST. Use DELETE only after identifying the original unresolved request and deciding to abandon it. When the response confirms release, that claim needs no cancellation. A GET or DELETE `404` alone does not prove that Site creation is impossible or that the prefix was released. If GET on the ID from an unconfirmed POST returns `404`, or a retried DELETE returns `404` after its response was lost, give the operator the original ID and request details. Before creating a replacement, have them confirm that no Site create or IPAM grant remains for that request. Do not submit a fresh POST while the original result remains unconfirmed.
  </Accordion>
  <Accordion title="Find a Subnet After a Lost Create Response">
    If REST returns `504` with `retryable: true` and no `data.id`, you can retry POST. If you lost the response or the outcome is unconfirmed and you have no subnet ID, list subnets in the original VPC using the request's name as the search query. Replace the sample VPC ID as in the create example. The `query` parameter searches name, description, and status. If the subnet may have been renamed, repeat the listing without `query`. Do not filter by `Ready`, because the original claim can still be `Pending`.
    <Code src="snippets/input/find_subnet.sh" title="Example Call" />
    <Code src="snippets/output/find_subnet.json" title="Example Response Body" />

    The command includes response headers. Use `X-Pagination` to request the remaining pages. Concurrent changes can shift results between pages, and `CREATED_ASC` has no guaranteed order for equal timestamps. Even a scan of every page can miss the original subnet. Restart from page 1 if results change.

    Use the original VPC ID, IPv4 block ID, and prefix length to narrow the list. Several subnets can share all three. Even a matching name and description only suggest a candidate. If you cannot verify that it belongs to your original request, do not DELETE it and ask the operator to investigate. Finding no match, even after scanning every page, does not confirm that creation cannot complete. Do not submit a fresh POST while the original identity or outcome remains unclear.
  </Accordion>
  <Accordion title="Add a VPC Prefix">
    Add a VPC Prefix to the Ready `FNN` VPC created above at a Registered Site. Use a Ready IP Block granted to the Tenant through an Allocation (`managed: true`) at that Site; the block determines the VPC Prefix's address family. Specify `prefixLength` to allocate any available CIDR of that length, or specify `prefix` to reserve an exact network-aligned CIDR from the block.
    <Code src="snippets/input/create_vpc_prefix.sh" title="Automatic Allocation" />
    <Code src="snippets/output/create_vpc_prefix.json" title="Automatic Allocation Response" />
    <Code src="snippets/input/create_vpc_prefix_explicit.sh" title="Explicit CIDR Allocation" />
    <Code src="snippets/output/create_vpc_prefix_explicit.json" title="Explicit CIDR Allocation Response" />
  </Accordion>
</AccordionGroup>

## Managing IP Blocks

<AccordionGroup>
  <Accordion title="Add an IP Block">
    NICo already creates an IP Block for each fabric prefix the Site reports, so add one only for another range. A range that overlaps an existing Site IP Block returns 409.
    <Code src="snippets/input/add_ip_block.sh" title="Example Call" />
    <Code src="snippets/output/add_ip_block.json" title="Example Response" />
  </Accordion>
  <Accordion title="Allocate an IP Block">
    <Code src="snippets/input/allocate_ip_block.sh" title="Example Call" />
    <Code src="snippets/output/allocate_ip_block.json" title="Example Response" />
  </Accordion>
</AccordionGroup>

## Managing Network Security Groups

<AccordionGroup>
  <Accordion title="Retrieve All Network Security Groups">
    <Code src="snippets/input/get_nsgs.sh" title="Example Call" />
    <Code src="snippets/output/get_nsgs.json" title="Example Response" />
  </Accordion>
  <Accordion title="Create a Network Security Group that Limits Traffic">
    <Code src="snippets/input/create_nsg_limit_traffic.sh" title="Example Call" />
    <Code src="snippets/output/create_nsg_limit_traffic.json" title="Example Response" />
  </Accordion>
  <Accordion title="Create a Network Security Group that Permits All Traffic">
    <Code src="snippets/input/create_nsg_permit_all.sh" title="Example Call" />
    <Code src="snippets/output/create_nsg_permit_all.json" title="Example Response" />
  </Accordion>
  <Accordion title="Modify the Rules for a Network Security Group">
    <Code src="snippets/input/update_nsg_rules.sh" title="Example Call" />
    <Code src="snippets/output/update_nsg_rules.json" title="Example Response" />
  </Accordion>
</AccordionGroup>

## Accessing the Serial Console

Follow [SSH Console Setup and Access](../../docs/configuration/ssh-console.md)
for service prerequisites, Provider and Tenant configuration, key-group
synchronization, Instance attachments, and the SSH connection procedure.

The Site's `serialConsoleHostname` advertises the endpoint used to construct
`serialConsoleUrl`. It does not deploy the service or authorize connections.
`isSerialConsoleEnabled`, `serialConsoleIdleTimeout`, and
`serialConsoleMaxSessionLength` are deprecated and have no effect on SOL.

<AccordionGroup>
  <Accordion title="Advertise the Site's Serial Console Hostname">
    Run this request as a Provider Admin after deploying a reachable SSH Console endpoint.
    <Code src="snippets/input/configure_serial_console_hostname.sh" title="Example Call" />
    <Code src="snippets/output/configure_serial_console_hostname.json" title="Example Response" />
  </Accordion>
  <Accordion title="Add an SSH Key Group">
    The SSH key should be in RSA, ECDSA, or ED25519 format. Add the SSH Key Group:
    <Code src="snippets/input/add_ssh_key_group.sh" title="Example Call" />
    Group updates require the latest `version` from a GET of the SSH Key Group.
    <Code src="snippets/output/add_ssh_key_group.json" title="Example Response" />
  </Accordion>
  <Accordion title="Add a Public SSH Key">
    <Code src="snippets/input/add_ssh_key.sh" title="Example Call" />
    <Code src="snippets/output/add_ssh_key.json" title="Example Response" />
  </Accordion>
  <Accordion title="Add the Public SSH Key to the Key Group">
    Specify the new and existing key IDs to keep in the `sshKeyIds` field.
    <Code src="snippets/input/add_key_to_group.sh" title="Example Call" />
    <Code src="snippets/output/add_key_to_group.json" title="Example Response" />
  </Accordion>
  <Accordion title="Add Sites to the Key Group">
    Specify the new and existing Site IDs to keep in the `siteIds` field. You can combine this step and the preceding step by specifying both the SSH Key IDs and Site IDs in the same request.
    <Code src="snippets/input/add_sites_to_key_group.sh" title="Example Call" />
    <Code src="snippets/output/add_sites_to_key_group.json" title="Example Response" />
  </Accordion>
</AccordionGroup>

Once the group's association with the target Site is `Synced`, attach the group
using the Instance's `sshKeyGroupIds` field. That field replaces the complete
attachment list, include every group that should retain access. Connect using
the Instance's returned `serialConsoleUrl` and the matching private key.
