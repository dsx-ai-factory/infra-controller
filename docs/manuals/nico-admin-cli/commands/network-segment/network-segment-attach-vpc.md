# `nico-admin-cli network-segment attach-vpc`

*[Network commands](../../network.md) › [network-segment](./network-segment.md) › **attach-vpc***

## NAME

nico-admin-cli-network-segment-attach-vpc - Attach Network Segment to
VPC

## SYNOPSIS

```text
nico-admin-cli network-segment attach-vpc <--id>
<--vpc-id> [--force] [-h|--help]
```

## DESCRIPTION

Attach Network Segment to VPC

## OPTIONS

`--id <ID>`

ID of the network segment

`--vpc-id <VPC_ID>`

ID of the VPC

`--force`

Allow reassigning a segment that is attached to another VPC

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli network-segment attach-vpc --id 12345678-1234-5678-90ab-cdef01234567 --vpc-id abcdef01-2345-6789-abcd-ef0123456789
nico-admin-cli network-segment attach-vpc --id 12345678-1234-5678-90ab-cdef01234567 --vpc-id abcdef01-2345-6789-abcd-ef0123456789 --force
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
