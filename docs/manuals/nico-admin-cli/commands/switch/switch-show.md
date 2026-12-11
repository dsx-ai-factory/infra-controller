# `nico-admin-cli switch show`

*[Hardware commands](../../hardware.md) › [switch](./switch.md) › **show***

## NAME

nico-admin-cli-switch-show - Show switch information

## SYNOPSIS

```text
nico-admin-cli switch show [OPTIONS] [SWITCH_ID]
```

## DESCRIPTION

Show switch information

## OPTIONS

`--sort-by <SORT_BY> [default: primary-id]`

Sort list output by the specified field

*Possible values:*

> - primary-id: Sort by the primary ID
>
> - state: Sort by state

`-h, --help`

Print help (see a summary with '-h')

[*SWITCH_ID*]

The switch ID to query. Omit to show all switches.

## Examples

```sh
nico-admin-cli switch show
nico-admin-cli switch show 12345678-1234-5678-90ab-cdef01234567
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
