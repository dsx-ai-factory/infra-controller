# `nico-admin-cli site-explorer mlx-devices`

*[Tenant commands](../../tenant.md) › [site-explorer](./site-explorer.md) › **mlx-devices***

## NAME

nico-admin-cli-site-explorer-mlx-devices - Report Mellanox/BlueField
device NIC firmware from explored Redfish data.

## SYNOPSIS

```text
nico-admin-cli site-explorer mlx-devices [--host]
[--nic-mode-only] [--expected-version]
[-h|--help]
```

## DESCRIPTION

Report Mellanox/BlueField device NIC firmware from explored Redfish
data.

## OPTIONS

`--host <HOST>`

Restrict to devices found under this host BMC IP

`--nic-mode-only`

Only devices operating as NICs: their DPU BMC reports NIC mode, or they
have a SuperNIC SKU and the mode is unknown

`--expected-version <EXPECTED_VERSION>`

Only devices whose NIC firmware is below this version (e.g. 32.42.1000)

`-h, --help`

Print help (see a summary with '-h')

## Examples

```sh
nico-admin-cli site-explorer mlx-devices
nico-admin-cli site-explorer mlx-devices --host 192.0.2.20
nico-admin-cli site-explorer mlx-devices --nic-mode-only --expected-version 32.42.1000
```

---

**Related:** [Tenant commands](../../tenant.md) · [CLI reference index](../../README.md)
