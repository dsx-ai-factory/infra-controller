# `nico-admin-cli extension-service show`

*[Tenant commands](../../tenant.md) › [extension-service](./extension-service.md) › **show***

## NAME

nico-admin-cli-extension-service-show - Show extension service
information

## SYNOPSIS

```text
nico-admin-cli extension-service show [-i|--id]
[-t|--type] [-n|--name]
[-o|--tenant-organization-id] [-h|--help]
```

## DESCRIPTION

Display extension service information, including the address families
required by its service VPC interfaces and the registration lifecycle
reason. An unavailable family can keep the registration in Creating. Use
extension-service show-instances to inspect instance attachments.

## OPTIONS

`-i, --id <ID>`

The extension service ID to show (leave empty to show all)

`-t, --type <SERVICE_TYPE>`

Filter by service type (optional)

*Possible values:*

> - kubernetes-pod
>
> - dpf-helm-chart

`-n, --name <SERVICE_NAME>`

Filter by service name (optional)

`-o, --tenant-organization-id <TENANT_ORGANIZATION_ID>`

Filter by tenant organization ID (optional)

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli extension-service show
nico-admin-cli extension-service show --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli extension-service show --type kubernetes-pod
nico-admin-cli extension-service show --name my-service
nico-admin-cli extension-service show --tenant-organization-id fds34511233a
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
