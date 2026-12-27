# `nico-admin-cli os-image delete`

*[Tenant commands](../../tenant.md) › [os-image](./os-image.md) › **delete***

## NAME

nico-admin-cli-os-image-delete - Delete an OS image entry that is not
used on any instances.

## SYNOPSIS

```text
nico-admin-cli os-image delete <-i|--id>
<-t|--tenant-org-id> [-h|--help]
```

## DESCRIPTION

Delete an OS image entry that is not used on any instances.

## OPTIONS

`-i, --id <ID>`

uuid of the OS image to delete.

`-t, --tenant-org-id <TENANT_ORG_ID>`

Tenant organization identifier of OS image to delete.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli os-image delete --id 12345678-1234-5678-90ab-cdef01234567 --tenant-org-id fds34511233a
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
