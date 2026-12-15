# `nico-admin-cli vpc-peering show`

*[Network commands](../../network.md) › [vpc-peering](./vpc-peering.md) › **show***

## NAME

nico-admin-cli-vpc-peering-show - Show list of VPC peerings.

## SYNOPSIS

```text
nico-admin-cli vpc-peering show [--id] [--vpc-id]
[-h|--help]
```

## DESCRIPTION

Show list of VPC peerings.

## OPTIONS

`--id <ID>`

The ID of the VPC peering to show

`--vpc-id <VPC_ID>`

The ID of the VPC to show VPC peerings for

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli vpc-peering show
nico-admin-cli vpc-peering show --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli vpc-peering show --vpc-id 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
