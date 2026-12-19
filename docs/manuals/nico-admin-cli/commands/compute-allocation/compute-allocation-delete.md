# `nico-admin-cli compute-allocation delete`

*[Tenant commands](../../tenant.md) › [compute-allocation](./compute-allocation.md) › **delete***

## NAME

nico-admin-cli-compute-allocation-delete - Delete a compute allocation

## SYNOPSIS

```text
nico-admin-cli compute-allocation delete <-i|--id>
<-t|--tenant-organization-id> [-h|--help]
```

## DESCRIPTION

Delete a compute allocation

## OPTIONS

`-i, --id <ID>`

Compute allocation ID to delete

`-t, --tenant-organization-id <TENANT_ORGANIZATION_ID>`

Tenant organization ID for the compute allocation

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli compute-allocation delete --id 12345678-1234-5678-90ab-cdef01234567 --tenant-organization-id fds34511233a
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
