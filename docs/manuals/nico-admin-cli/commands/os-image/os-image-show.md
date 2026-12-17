# `nico-admin-cli os-image show`

*[Tenant commands](../../tenant.md) › [os-image](./os-image.md) › **show***

## NAME

nico-admin-cli-os-image-show - Show one or more OS image entries in the
catalog.

## SYNOPSIS

```text
nico-admin-cli os-image show [-i|--id]
[-t|--tenant-org-id] [-h|--help]
```

## DESCRIPTION

Show one or more OS image entries in the catalog.

## OPTIONS

`-i, --id <ID>`

uuid of the OS image to show.

`-t, --tenant-org-id <TENANT_ORG_ID>`

Tenant organization identifier to filter OS images listing.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli os-image show --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli os-image show --tenant-org-id fds34511233a
nico-admin-cli os-image show
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
