# `nico-admin-cli instance-type show`

*[Tenant commands](../../tenant.md) › [instance-type](./instance-type.md) › **show***

## NAME

nico-admin-cli-instance-type-show - Show one or more instance types

## SYNOPSIS

```text
nico-admin-cli instance-type show [-i|--id]
[-s|--show-stats] [--extended] [-h|--help]
```

## DESCRIPTION

Show one or more instance types. In table output, --extended adds the
Filters column when listing multiple instance types. A single result
always includes Filters.

## OPTIONS

`-i, --id <ID>`

Optional, instance type ID to restrict the search

`-s, --show-stats <SHOW_STATS>`

Optional, show counts for allocations of instance types

*Possible values:*

> - true
>
> - false

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli instance-type show
nico-admin-cli instance-type show --id 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli instance-type show --show-stats true
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
