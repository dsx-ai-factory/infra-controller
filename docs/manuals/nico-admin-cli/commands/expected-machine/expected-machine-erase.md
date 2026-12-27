# `nico-admin-cli expected-machine erase`

*[Tenant commands](../../tenant.md) › [expected-machine](./expected-machine.md) › **erase***

## NAME

nico-admin-cli-expected-machine-erase - Erase all expected machines

## SYNOPSIS

```text
nico-admin-cli expected-machine erase [--confirm]
[--allow-delete-with-actual-inventory] [-h|--help]
```

## DESCRIPTION

Erase all expected machines

## OPTIONS

`--confirm`

Required to erase all expected machine records.

`--allow-delete-with-actual-inventory`

Allow erase even if a machine or explored endpoint still exists for a
BMC MAC.

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli expected-machine erase --confirm
nico-admin-cli expected-machine erase --confirm --allow-delete-with-actual-inventory
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
