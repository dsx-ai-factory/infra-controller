# `nico-admin-cli mlx config query`

*[Hardware commands](../../hardware.md) › [mlx](./mlx.md) › [config](./mlx-config.md) › **query***

## NAME

nico-admin-cli-mlx-config-query - Query device configuration values

## SYNOPSIS

```text
nico-admin-cli mlx config query [-h|--help]
<MACHINE_ID> <DEVICE_ID> <REGISTRY_NAME> [VARIABLES]
```

## DESCRIPTION

Query device configuration values

## OPTIONS

`-h, --help`

Print help

`<MACHINE_ID>`

Carbide Machine ID

`<DEVICE_ID>`

Device ID is the PCI or mst path on the target machine

`<REGISTRY_NAME>`

Backing variable registry to query against

[*VARIABLES*]

Variables to query, all if unset.

---

**Related:** [Hardware commands](../../hardware.md) · [CLI reference index](../../README.md)
