# `nico-admin-cli sku replace`

*[Hardware commands](../../hardware.md) › [sku](./sku.md) › **replace***

## NAME

nico-admin-cli-sku-replace - Replace the component list of a SKU

## SYNOPSIS

```text
nico-admin-cli sku replace [--id] [-h|--help]
<FILENAME>
```

## DESCRIPTION

Replace the component list of a SKU

## OPTIONS

`--id <ID>`

override the ID of the SKU in the file data

`-h, --help`

Print help (see a summary with '-h')

`<FILENAME>`

The filename of the SKU data

## Examples

```sh
nico-admin-cli sku replace ./skus.json --id DGX-H100-640GB
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
