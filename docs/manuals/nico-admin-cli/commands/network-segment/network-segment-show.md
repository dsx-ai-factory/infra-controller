# `nico-admin-cli network-segment show`

*[Network commands](../../network.md) › [network-segment](./network-segment.md) › **show***

## NAME

nico-admin-cli-network-segment-show - Display Network Segment
information

## SYNOPSIS

```text
nico-admin-cli network-segment show [-t|--tenant-org-id]
[-n|--name] [-h|--help] [NETWORK]
```

## DESCRIPTION

Display Network Segment information

## OPTIONS

`-t, --tenant-org-id <TENANT_ORG_ID>`

The Tenant Org ID to query

`-n, --name <NAME>`

The VPC name to query

`-h, --help`

Print help (see a summary with '-h')

[*NETWORK*]

The network segment to query, leave empty for all (default)

## Examples

```sh
nico-admin-cli network-segment show
nico-admin-cli network-segment show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli network-segment show --tenant-org-id fds34511233a
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
