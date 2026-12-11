# `nico-admin-cli network-security-group show`

*[Network commands](../../network.md) › [network-security-group](./network-security-group.md) › **show***

## NAME

nico-admin-cli-network-security-group-show - Show one or more network
security groups

## SYNOPSIS

```text
nico-admin-cli network-security-group show [--extended]
[-h|--help] [ID]
```

## DESCRIPTION

Show one or more network security groups

## OPTIONS

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

[*ID*]

Optional, network security group ID to restrict the search

## Examples

```sh
nico-admin-cli network-security-group show
nico-admin-cli network-security-group show 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
