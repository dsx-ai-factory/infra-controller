# `nico-admin-cli site-prefix update`

*[Network commands](../../network.md) › [site-prefix](./site-prefix.md) › **update***

## NAME

nico-admin-cli-site-prefix-update - Replace the complete metadata
document on a tenant-managed SitePrefix

## SYNOPSIS

```text
nico-admin-cli site-prefix update <--tenant-organization-id>
<--name> [--description] [--label]
[--if-version-match] [-h|--help] <SITE_PREFIX_ID>
```

## DESCRIPTION

Replace the complete metadata document on a tenant-managed SitePrefix

Tenant ownership, CIDR, authority, and routing scope are immutable.

## OPTIONS

`--tenant-organization-id <TENANT_ORGANIZATION_ID>`

Owning tenant organization; Core rejects a different tenant

`--name <NAME>`

Replacement SitePrefix name

`--description <DESCRIPTION>`

Replacement description; omit this option to clear the description

`--label <KEY[:VALUE]>`

Replacement metadata label; repeat for more than one and omit all labels
to clear them

`--if-version-match <VERSION>`

Update only when the stored SitePrefix has this
V`<number>`-T`<Unix-epoch-microseconds>` version

`-h, --help`

Print help (see a summary with '-h')

`<SITE_PREFIX_ID>`

SitePrefix to update

## Examples

```sh
nico-admin-cli site-prefix update 12345678-1234-5678-90ab-cdef01234567 --tenant-organization-id fds34511233a --name production-space --description "Production private address space" --label environment:production
nico-admin-cli site-prefix update 12345678-1234-5678-90ab-cdef01234567 --tenant-organization-id fds34511233a --name production-space --if-version-match V4-T1750000000000000
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
