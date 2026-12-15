# `nico-admin-cli sku assign`

*[Hardware commands](../../hardware.md) › [sku](./sku.md) › **assign***

## NAME

nico-admin-cli-sku-assign - Assign a SKU to a machine

## SYNOPSIS

```text
nico-admin-cli sku assign [--force] [-h|--help]
<SKU_ID> <MACHINE_ID>
```

## DESCRIPTION

Assign a SKU to a machine

## OPTIONS

`--force`

`-h, --help`

Print help (see a summary with '-h')

`<SKU_ID>`

`<MACHINE_ID>`

## Examples

```sh
nico-admin-cli sku assign DGX-H100-640GB 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli sku assign DGX-H100-640GB 12345678-1234-5678-90ab-cdef01234567 --force
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
