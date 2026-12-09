# `nico-admin-cli expected-machine erase`

*[Tenant commands](../../tenant.md) › [expected-machine](./expected-machine.md) › **erase***

## NAME

nico-admin-cli-expected-machine-erase - Erase all expected machines

## SYNOPSIS

```text
nico-admin-cli expected-machine erase [--confirm]
[--allow-delete-with-actual-inventory] [--extended]
[--sort-by] [-h|--help]
```

## DESCRIPTION

Erase all expected machines

## OPTIONS

`--confirm`

Required to erase all expected machine records.

`--allow-delete-with-actual-inventory`

Allow erase even if a machine or explored endpoint still exists for a
BMC MAC.

`--extended`

Extended result output.

This is used by measured boot, where basic output contains just what you
probably care about, and "extended" output also dumps out all the
internal UUIDs that are used to associate instances.

`--sort-by <SORT_BY> [default: primary-id]`

Sort output by specified field

*Possible values:*

> - primary-id: Sort by the primary ID
>
> - state: Sort by state

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli expected-machine erase --confirm
nico-admin-cli expected-machine erase --confirm --allow-delete-with-actual-inventory
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
