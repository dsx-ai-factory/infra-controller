# `nico-admin-cli nvl-partition show`

*[Hardware commands](../../hardware.md) › [nvl-partition](./nvl-partition.md) › **show***

## NAME

nico-admin-cli-nvl-partition-show - Display NvLink partition information

## SYNOPSIS

```text
nico-admin-cli nvl-partition show [-t|--tenant-org-id]
[-n|--name] [-h|--help] [ID]
```

## DESCRIPTION

Display NvLink partition information

## OPTIONS

`-t, --tenant-org-id <TENANT_ORG_ID>`

Optional, Tenant Organization ID to search for

`-n, --name <NAME>`

Optional, NvLink Partition Name to search for

`-h, --help`

Print help (see a summary with '-h')

[*ID*] [default: ]

Optional, NvLink Partition ID to search for

## Examples

```sh
nico-admin-cli nvl-partition show
nico-admin-cli nvl-partition show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli nvl-partition show --tenant-org-id fds34511233a
nico-admin-cli nvl-partition show --name my-partition
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
