# `nico-admin-cli sku`

*[Hardware commands](../../hardware.md) › **sku***

## NAME

nico-admin-cli-sku - Manage machine SKUs

## SYNOPSIS

```text
nico-admin-cli sku [-h|--help] <subcommands>
```

## DESCRIPTION

Manage machine SKUs

## OPTIONS

`-h, --help`

Print help

## Subcommands

| Subcommand | Description |
|---|---|
| [`show`](./sku-show.md) | Show SKU information |
| [`show-machines`](./sku-show-machines.md) | Show what machines are assigned a SKU |
| [`generate`](./sku-generate.md) | Generate SKU information from an existing machine |
| [`create`](./sku-create.md) | Create SKUs from a file |
| [`delete`](./sku-delete.md) | Delete a SKU |
| [`assign`](./sku-assign.md) | Assign a SKU to a machine |
| [`unassign`](./sku-unassign.md) | Unassign a SKU from a machine |
| [`verify`](./sku-verify.md) | Verify a machine against its SKU |
| [`update-metadata`](./sku-update-metadata.md) | Update the metadata of a SKU |
| [`bulk-update-metadata`](./sku-bulk-update-metadata.md) | Update multiple SKU's metadata from a file |
| [`replace`](./sku-replace.md) | Replace the component list of a SKU |

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
