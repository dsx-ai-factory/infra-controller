# `nico-admin-cli sku update-metadata`

*[Hardware commands](../../hardware.md) › [sku](./sku.md) › **update-metadata***

## NAME

nico-admin-cli-sku-update-metadata - Update the metadata of a SKU

## SYNOPSIS

```text
nico-admin-cli sku update-metadata [--description]
[--device-type] [-h|--help] <SKU_ID>
```

## DESCRIPTION

Update the metadata of a SKU

## OPTIONS

`--description <DESCRIPTION>`

Update the SKU's description

`--device-type <DEVICE_TYPE>`

Update the SKU's device type

`-h, --help`

Print help (see a summary with '-h')

`<SKU_ID>`

SKU ID of the SKU to update

## Examples

```sh
nico-admin-cli sku update-metadata DGX-H100-640GB --description "DGX H100 640GB"
nico-admin-cli sku update-metadata DGX-H100-640GB --device-type gpu-server
nico-admin-cli sku update-metadata DGX-H100-640GB --description "DGX H100 640GB" --device-type gpu-server
```

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
