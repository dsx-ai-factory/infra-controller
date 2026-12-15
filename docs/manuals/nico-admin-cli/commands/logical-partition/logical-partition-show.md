# `nico-admin-cli logical-partition show`

*[Network commands](../../network.md) › [logical-partition](./logical-partition.md) › **show***

## NAME

nico-admin-cli-logical-partition-show - Display logical partition
information

## SYNOPSIS

```text
nico-admin-cli logical-partition show [-n|--name]
[-h|--help] [ID]
```

## DESCRIPTION

Display logical partition information

## OPTIONS

`-n, --name <NAME>`

Optional, Logical Partition Name to search for

`-h, --help`

Print help (see a summary with '-h')

[*ID*] [default: ]

Optional, Logical Partition ID to search for

## Examples

```sh
nico-admin-cli logical-partition show
nico-admin-cli logical-partition show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli logical-partition show --name my-partition
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
