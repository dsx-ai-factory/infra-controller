# `nico-admin-cli instance show`

*[Tenant commands](../../tenant.md) › [instance](./instance.md) › **show***

## NAME

nico-admin-cli-instance-show - Display instance information

## SYNOPSIS

```text
nico-admin-cli instance show [OPTIONS] [ID]
```

## DESCRIPTION

Display instance information. A single instance includes its extension
services, desired service VPCs, attachment IDs, and deployment status.
RUNNING reflects the deployment Core observed. For Helm services without
service interfaces, RUNNING means Core observed placement on each target
DPU. With service interfaces, RUNNING also requires current DPU network
acknowledgement and a converged DPF ServiceChain for every service
interface on the Kubernetes Node that Core recorded for it, matched by
name and UID. Verify workload health and traffic separately. For IPv4
service interfaces, also verify DHCP leases separately. Service VPC IDs
can be blank for services without a desired VPC, including terminating
attachments. Config Status shows Removing when Core marks an attachment
as removed, even if its last observed Deployment Status is RUNNING.
Attachment ID and both status columns can be blank if the response has
no status for the service, and legacy attachments can lack an ID. For a
retained VPC selection during cleanup, use extension-service
show-instances.

## OPTIONS

`-e, --extrainfo`

`-t, --tenant-org-id <TENANT_ORG_ID>`

The Tenant Org ID to query

`-v, --vpc-id <VPC_ID>`

The VPC ID to query.

`--label-key <LABEL_KEY>`

The key of label instance to query

`--label-value <LABEL_VALUE>`

The value of label instance to query

`--instance-type-id <INSTANCE_TYPE_ID>`

The instance type ID to query.

`--sort-by <SORT_BY> [default: primary-id]`

Sort list output by the specified field

*Possible values:*

> - primary-id: Sort by the primary ID
>
> - state: Sort by state

`-h, --help`

Print help (see a summary with '-h')

[*ID*] [default: ]

The instance ID to query, leave empty for all (default)

## Examples

```sh
nico-admin-cli instance show
nico-admin-cli instance show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli instance show --tenant-org-id fds34511233a
nico-admin-cli instance show --vpc-id abcdef01-2345-6789-abcd-ef0123456789
nico-admin-cli instance show --label-key role --label-value training
nico-admin-cli instance show --instance-type-id 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
