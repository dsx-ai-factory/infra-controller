# `nico-admin-cli vpc-prefix show`

*[Network commands](../../network.md) › [vpc-prefix](./vpc-prefix.md) › **show***

## NAME

nico-admin-cli-vpc-prefix-show

## SYNOPSIS

```text
nico-admin-cli vpc-prefix show [--vpc-id] [--contains]
[--contained-by] [--deleted] [-h|--help]
[VpcPrefixSelector]
```

## DESCRIPTION

## OPTIONS

`--vpc-id <VpcId>`

Search by VPC ID

`--contains <address-or-prefix>`

Search by an address or prefix the VPC prefix contains

`--contained-by <prefix>`

Search by a prefix containing the VPC prefix

`--deleted <DELETED> [default: exclude]`

Include soft-deleted VPC prefixes

*Possible values:*

> - exclude: Exclude deleted resources (default behavior)
>
> - only: Return only deleted resources
>
> - include: Include both deleted and non-deleted resources

`-h, --help`

Print help (see a summary with '-h')

[*VpcPrefixSelector*]

The VPC prefix (by ID or exact unique prefix) to show (omit for all)

## Examples

```sh
nico-admin-cli vpc-prefix show
nico-admin-cli vpc-prefix show 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli vpc-prefix show 10.0.0.0/24
nico-admin-cli vpc-prefix show --vpc-id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli vpc-prefix show --contains 10.0.0.5
nico-admin-cli vpc-prefix show --contained-by 10.0.0.0/16
```

---

**Related:** [Network commands](../../network.md) · [CLI reference index](../../README.md)
