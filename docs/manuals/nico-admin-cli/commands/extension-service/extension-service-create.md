# `nico-admin-cli extension-service create`

*[Tenant commands](../../tenant.md) › [extension-service](./extension-service.md) › **create***

## NAME

nico-admin-cli-extension-service-create - Create an extension service

## SYNOPSIS

```text
nico-admin-cli extension-service create [-i|--id]
<-n|--name> <-t|--type> [--dpu-target]
[--service-vpc-family] [--description]
<--tenant-organization-id> <-d|--data>
[--registry-url] [--username] [--password]
[--observability] [-h|--help]
```

## DESCRIPTION

Create an extension service. A DOCA Platform Framework (DPF) Helm chart
service requires DPF to be enabled in the Core site configuration
(`enabled = true` in the `[dpf]` table, the default). Core returns
FAILED_PRECONDITION if DPF is disabled.

## OPTIONS

`-i, --id <SERVICE_ID>`

The extension service ID to create (optional)

`-n, --name <SERVICE_NAME>`

Extension service name

`-t, --type <SERVICE_TYPE>`

Extension service type

*Possible values:*

> - kubernetes-pod
>
> - dpf-helm-chart

`--dpu-target <DPU_TARGET>`

Immutable Helm placement policy: primary = primary DPU, all-active =
DPUs used by instance networking, all = all attached DPUs. Required for
dpf-helm-chart and unsupported for kubernetes-pod

*Possible values:*

> - primary
>
> - all-active
>
> - all

`--service-vpc-family <SERVICE_VPC_FAMILY>`

Declare one service interface for a DPF Helm chart. Omit for no service
network. A new registration stays in Creating until at least one
supported DPF deployment lists the family in its
`service_vpc_enabled_address_families` setting. Attaching the service
to an instance also requires the family on every target DPU's
deployment. Before you enable a family, install and verify its Container
Network Interface (CNI) runtime and NetworkAttachmentDefinition (NAD).
IPv4 uses the DHCP CNI plugin, and IPv6 uses `nico-service-vpc-ipam`.
Verify attachments on a test (canary) instance before you attach other
workloads. Enabling a family admits attachments on every DPU of that
deployment, so restrict who can change attachments until verification
completes. Core does not check the CNI runtime or NAD. Attaching the
service also requires conditions that Core checks, for example a
physical host interface on a VPC network for each target DPU, FNN
virtualization for the selected VPC and those host VPCs, and an eligible
prefix for the family in the selected VPC. An admitted attachment can
remain Pending until Core observes its service interfaces.

*Possible values:*

> - ipv4: IPv4 service interface
>
> - ipv6: IPv6 service interface

`--description <DESCRIPTION>`

Extension service description (optional)

`--tenant-organization-id <TENANT_ORGANIZATION_ID>`

Tenant organization ID

`-d, --data <DATA>`

Extension service data

`--registry-url <REGISTRY_URL>`

Registry URL for the service credential (optional)

`--username <USERNAME>`

Username for the service credential (optional)

`--password <PASSWORD>`

Password for the service credential (optional)

`--observability <OBSERVABILITY>`

JSON array containing a defined set of extension observability configs
(optional)

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli extension-service create --name my-service --type kubernetes-pod --tenant-organization-id fds34511233a --data '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"my-service"},"spec":{"containers":[{"name":"service","image":"my-registry/my-service:1.0"}]}}'
nico-admin-cli extension-service create --name my-helm-service --type dpf-helm-chart --tenant-organization-id fds34511233a --dpu-target all-active --service-vpc-family ipv4 --data '{"repoURL":"oci://registry.example.com/charts","chartName":"my-service","chartVersion":"1.2.3","serviceID":"my-service","deployInCluster":false,"security":{"privileged":false}}'
nico-admin-cli extension-service create --id 12345678-1234-5678-90ab-cdef01234567 --name my-service --type kubernetes-pod --tenant-organization-id fds34511233a --description "Front-end telemetry agent" --data '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"my-service"},"spec":{"containers":[{"name":"service","image":"my-registry/my-service:1.0"}]}}'
nico-admin-cli extension-service create --name my-service --type kubernetes-pod --tenant-organization-id fds34511233a --registry-url my-registry.example.com --username admin --password mypassword --data '{"apiVersion":"v1","kind":"Pod","metadata":{"name":"my-service"},"spec":{"containers":[{"name":"service","image":"my-registry.example.com/my-service:1.0"}]}}'
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
