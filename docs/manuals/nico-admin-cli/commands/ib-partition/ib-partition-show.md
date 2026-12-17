# `nico-admin-cli ib-partition show`

*[Network commands](../../network.md) › [ib-partition](./ib-partition.md) › **show***

## NAME

nico-admin-cli-ib-partition-show - Display InfiniBand Partition
information

## SYNOPSIS

```text
nico-admin-cli ib-partition show [-t|--tenant-org-id]
[-n|--name] [-h|--help] [ID]
```

## DESCRIPTION

Display InfiniBand Partition information

## OPTIONS

`-t, --tenant-org-id <TENANT_ORG_ID>`

The Tenant Org ID to query

`-n, --name <NAME>`

The InfiniBand Partition name to query

`-h, --help`

Print help (see a summary with '-h')

[*ID*]

The InfiniBand Partition ID to query, leave empty for all (default)

## Examples

```sh
nico-admin-cli ib-partition show
nico-admin-cli ib-partition show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli ib-partition show --tenant-org-id fds34511233a
nico-admin-cli ib-partition show --name my-partition
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
