# `nico-admin-cli sku generate`

*[Hardware commands](../../hardware.md) › [sku](./sku.md) › **generate***

## NAME

nico-admin-cli-sku-generate - Generate SKU information from an existing
machine

## SYNOPSIS

```text
nico-admin-cli sku generate [--id] [--extended]
[-h|--help] <MACHINE_ID>
```

## DESCRIPTION

Generate SKU information from an existing machine

## OPTIONS

`--id <ID>`

override the ID of the SKU

`--extended`

Include additional details in the output

`-h, --help`

Print help (see a summary with '-h')

`<MACHINE_ID>`

The machine id of the machine to use to generate a SKU

## Examples

```sh
nico-admin-cli sku generate 12345678-1234-5678-90ab-cdef01234567
nico-admin-cli sku generate 12345678-1234-5678-90ab-cdef01234567 --id DGX-H100-640GB
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
