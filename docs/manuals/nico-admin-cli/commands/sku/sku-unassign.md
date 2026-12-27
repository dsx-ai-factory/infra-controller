# `nico-admin-cli sku unassign`

*[Hardware commands](../../hardware.md) › [sku](./sku.md) › **unassign***

## NAME

nico-admin-cli-sku-unassign - Unassign a SKU from a machine

## SYNOPSIS

```text
nico-admin-cli sku unassign [--force] [-h|--help]
<MACHINE_ID>
```

## DESCRIPTION

Unassign a SKU from a machine

## OPTIONS

`--force`

`-h, --help`

Print help (see a summary with '-h')

`<MACHINE_ID>`

The machine id of the machine to unassign

## Examples

```sh
nico-admin-cli sku unassign 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli sku unassign 12345678-1234-5678-90ab-cdef01234567 --force
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
