# `nico-admin-cli sku create`

*[Hardware commands](../../hardware.md) › [sku](./sku.md) › **create***

## NAME

nico-admin-cli-sku-create - Create SKUs from a file

## SYNOPSIS

```text
nico-admin-cli sku create [--id] [-h|--help]
<FILENAME>
```

## DESCRIPTION

Create SKUs from a file

## OPTIONS

`--id <ID>`

override the ID of the SKU in the file data

`-h, --help`

Print help (see a summary with '-h')

`<FILENAME>`

The filename of the SKU data

## Examples

```sh
nico-admin-cli sku create ./skus.json
nico-admin-cli sku create ./skus.json --id DGX-H100-640GB
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
