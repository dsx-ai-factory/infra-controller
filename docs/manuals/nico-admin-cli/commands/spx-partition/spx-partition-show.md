# `nico-admin-cli spx-partition show`

*[Network commands](../../network.md) › [spx-partition](./spx-partition.md) › **show***

## NAME

nico-admin-cli-spx-partition-show - Display SpectrumX Partition
information

## SYNOPSIS

```text
nico-admin-cli spx-partition show [-t|--tenant-org-id]
[-n|--name] [-h|--help] [ID]
```

## DESCRIPTION

Display SpectrumX Partition information

## OPTIONS

`-t, --tenant-org-id <TENANT_ORG_ID>`

The Tenant Org ID to query

`-n, --name <NAME>`

The SPX Partition name to query

`-h, --help`

Print help (see a summary with '-h')

[*ID*]

The SPX Partition ID to query, leave empty for all (default)

## Examples

```sh
nico-admin-cli spx-partition show
nico-admin-cli spx-partition show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli spx-partition show --tenant-org-id fds34511233a
nico-admin-cli spx-partition show --name my-partition
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
