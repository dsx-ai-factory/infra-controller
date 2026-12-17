# `nico-admin-cli tenant-key-set show`

*[Tenant commands](../../tenant.md) › [tenant-key-set](./tenant-key-set.md) › **show***

## NAME

nico-admin-cli-tenant-key-set-show - Display Tenant KeySet information

## SYNOPSIS

```text
nico-admin-cli tenant-key-set show [-t|--tenant-org-id]
[-h|--help] [ID]
```

## DESCRIPTION

Display Tenant KeySet information

## OPTIONS

`-t, --tenant-org-id <TENANT_ORG_ID>`

The Tenant Org ID to query

`-h, --help`

Print help (see a summary with '-h')

[*ID*] [default: ]

The Tenant KeySet ID in the format of `<tenant_org_id>`/`<keyset_id>` to
query, leave empty for all (default)

## Examples

```sh
nico-admin-cli tenant-key-set show
nico-admin-cli tenant-key-set show fds34511233a/87654321-4321-8765-cdef-0123456789ab
nico-admin-cli tenant-key-set show --tenant-org-id fds34511233a
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
